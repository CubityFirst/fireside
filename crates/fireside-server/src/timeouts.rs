//! Timeouts (see [`fireside_proto::timeouts`]): who's in one, what they can't do meanwhile, and
//! when it ends. The app and the IRC gateway both come through here, and the host's command line
//! writes to the same table.
//!
//! **Who's in one** is in the database, and in memory for every check. Both change with
//! `role_lock` held, in [`Ctx::time_out`], [`Ctx::lift_timeout`] and [`Ctx::sync_timeouts`], so
//! starting, replacing, lifting and running out never cross. Someone is timed out until one of
//! those says otherwise, whatever the clock says: [`run`] ends them when they're due, within a
//! second or so.
//!
//! **What they can't do** is sorted in [`while_timed_out`], for every message a client can send.
//! Whatever others would see happens with the identity's gate held for reading ([`Timeouts::gate`]),
//! from the check until it's done, and a timeout starts with it held for writing. So something
//! already on its way finishes before the timeout starts, and nothing comes after it. Moderation
//! and administration go by `role_lock` instead.
//!
//! Locks are taken in this order: `role_lock`, [`crate::integrations::Integrations::hold`], a gate,
//! `held_lock`, `audit_lock`, `channel_lock`, video, the hub. Nobody holding a gate for reading waits
//! for the first two.
//!
//! **The audit log** has each one that's started, replaced, lifted or run out. The entry is stored in
//! one transaction with the change, by whoever made it, so there's one for everything that happened
//! and none for what didn't, also when the server and the host's command end the same one at once.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use clap::Subcommand;
use fireside_identity::Uid;
use fireside_proto::audit::{AuditChange, AuditEntry, AuditField, AuditKind, AuditSubject};
use fireside_proto::bans::{self, BannedBy};
use fireside_proto::timeouts::{MAX_SECS, MIN_SECS, OVER, OwnTimeout, Timeout, in_words, notice};
use fireside_proto::{ClientMsg, Hierarchy, Permissions, ServerMsg, SessionId, UserInfo};
use sqlx::SqliteConnection;
use tokio::sync::RwLockReadGuard;

use crate::Ctx;
use crate::audit::{entry, person, store, subject};
use crate::db::{Db, Without, now};

/// How often a running server looks for a change made on the host, at least.
const WATCH_EVERY: Duration = Duration::from_secs(5);
/// What someone whose screen share or camera ends with a timeout is told.
const STREAM_ENDED: &str = "you were timed out";
/// What the audit log says did something that nobody on the server did.
const HOST: &str = "The server's host";
const SERVER: &str = "The server";

/// Who is behind a change: someone on the server, or `None` for its host's command line.
pub type By<'a> = Option<&'a UserInfo>;

/// A timeout as it's stored, under its UID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Active {
    /// Unix seconds.
    until: i64,
    secs: u32,
    reason: String,
    by: Option<BannedBy>,
}

impl Active {
    /// How much is left at `now`. It's still on, so never nothing.
    fn left(&self, now: i64) -> u32 {
        (self.until - now).clamp(1, i64::from(self.secs.max(1))) as u32
    }
}

pub struct Timeouts {
    /// Who's in one right now. Never held across anything else, so it can be read anywhere, with
    /// the hub's lock too.
    active: RwLock<HashMap<String, Active>>,
    /// Shared between identities, by a hash of the UID.
    gates: Box<[tokio::sync::RwLock<()>]>,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self { active: Default::default(), gates: (0..256).map(|_| Default::default()).collect() }
    }
}

impl Timeouts {
    /// Is the identity `uid` timed out?
    pub fn is(&self, uid: &str) -> bool {
        self.active.read().unwrap().contains_key(uid)
    }

    /// What to answer `uid` when they try something they can't while timed out, if they are.
    pub fn refusal(&self, uid: &str) -> Option<String> {
        let active = self.active.read().unwrap();
        let left = in_words(active.get(uid)?.left(now()));
        Some(format!("You're timed out for another {left}, so you can't do that."))
    }

    /// What to tell `uid` about theirs at `now`, if they're timed out.
    pub fn own(&self, uid: &str, now: i64) -> Option<OwnTimeout> {
        let active = self.active.read().unwrap();
        active.get(uid).map(|t| OwnTimeout { left_secs: t.left(now), reason: t.reason.clone() })
    }

    fn shard(&self, uid: &str) -> &tokio::sync::RwLock<()> {
        let mut hasher = DefaultHasher::new();
        uid.hash(&mut hasher);
        &self.gates[hasher.finish() as usize % self.gates.len()]
    }

    /// While this is held, no timeout starts for `uid`. Take it before checking, and keep it until
    /// what was checked is done.
    pub async fn gate(&self, uid: &str) -> RwLockReadGuard<'_, ()> {
        self.shard(uid).read().await
    }
}

/// Whether someone who's timed out may send a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Meanwhile {
    /// It's reading, listening, private, or only their own business.
    May,
    /// It's taking part.
    MayNot,
    /// It's decided where it's handled: by whom a file is for, or with `role_lock` held for what
    /// goes by that, which nobody may wait for with a gate held.
    Decided,
}

/// Sorts every message there is. Deliberately without a catch-all: whoever adds one has to decide.
pub fn while_timed_out(msg: &ClientMsg) -> Meanwhile {
    match msg {
        // Reading.
        ClientMsg::FetchMembers
        | ClientMsg::FetchHistory { .. }
        | ClientMsg::FetchHistoryBefore { .. }
        | ClientMsg::FetchHistoryAround { .. }
        | ClientMsg::FetchPins { .. }
        | ClientMsg::FetchImage { .. }
        | ClientMsg::FetchUser { .. }
        | ClientMsg::FetchSound { .. }
        | ClientMsg::FetchAttachment { .. }
        | ClientMsg::FetchReadState
        | ClientMsg::FetchMentions { .. }
        | ClientMsg::MarkRead { .. }
        | ClientMsg::SearchMessages { .. }
        // Their own messages waiting for a moderator. It's only those: see `Ctx::moderates`.
        | ClientMsg::FetchHeld
        // Listening and watching. The hub has them muted.
        | ClientMsg::JoinVoice { .. }
        | ClientMsg::LeaveVoice
        | ClientMsg::SetVoiceState { .. }
        | ClientMsg::WatchVideo { .. }
        | ClientMsg::UnwatchVideo { .. }
        | ClientMsg::RequestKeyframe { .. }
        // Direct messages are between two people.
        | ClientMsg::SendDm { .. }
        | ClientMsg::AckDms { .. }
        // Whether they're there.
        | ClientMsg::SetPresence { .. }
        | ClientMsg::SetIdle { .. }
        // Taking back what nobody has seen.
        | ClientMsg::CancelUpload { .. }
        | ClientMsg::CancelScheduled { .. }
        | ClientMsg::StopVideo { .. }
        // Whose account it is, and getting back to being who they are. A new identity can't have it
        // meanwhile: see `Ctx::attach_account`.
        | ClientMsg::StartSignIn
        | ClientMsg::FinishSignIn(_)
        | ClientMsg::SignOut
        | ClientMsg::StoreBackup { .. }
        // A picture for something else, which is checked when it gets its turn.
        | ClientMsg::UploadImage { .. }
        // Refused whoever sends it.
        | ClientMsg::Hello { .. }
        | ClientMsg::Challenge => Meanwhile::May,

        ClientMsg::SendText { .. }
        | ClientMsg::EditMessage { .. }
        | ClientMsg::DeleteMessage { .. }
        // As a moderator, or taking back their own.
        | ClientMsg::ReviewHeld { .. }
        | ClientMsg::ScheduleText { .. }
        | ClientMsg::SetPinned { .. }
        | ClientMsg::React { .. }
        | ClientMsg::Typing { .. }
        | ClientMsg::RunCommand { .. }
        | ClientMsg::SetProfile { .. }
        | ClientMsg::StartVideo { .. }
        | ClientMsg::PlaySound { .. } => Meanwhile::MayNot,

        // Not for a channel, but for someone they're writing to. See `attachments::may_upload`.
        ClientMsg::StartUpload { .. }
        | ClientMsg::UploadChunk { .. }
        // With `role_lock` held, by `Client::run_admin` and where it's handled.
        | ClientMsg::Admin(_)
        | ClientMsg::SetEntrySound { .. }
        // What only moderators and administrators get to see. `Client::require` refuses it.
        | ClientMsg::FetchBans { .. }
        | ClientMsg::FetchTimeouts { .. }
        | ClientMsg::FetchAuditLog { .. }
        | ClientMsg::FetchAutomodWords
        | ClientMsg::FetchIntegrations => Meanwhile::Decided,
    }
}

/// What a client before [`fireside_proto::timeouts::SINCE`] gets instead of `msg`, if anything.
pub fn for_older_client(msg: ServerMsg) -> Option<ServerMsg> {
    let message = match msg {
        ServerMsg::TimedOut(Some(timeout)) => notice(&timeout),
        ServerMsg::TimedOut(None) => OVER.to_owned(),
        ServerMsg::Timeouts { .. } | ServerMsg::TimeoutSet(_) | ServerMsg::TimeoutEnded { .. } => return None,
        _ => return Some(msg),
    };
    Some(ServerMsg::Error { message })
}

/// uid, until, secs, reason, by_uid, by_nickname.
type ActiveRow = (String, i64, i64, String, Option<String>, Option<String>);

fn active((uid, until, secs, reason, by, by_nickname): ActiveRow) -> (String, Active) {
    let by = by.map(|uid| BannedBy { uid, nickname: by_nickname.unwrap_or_default() });
    (uid, Active { until, secs: secs.clamp(1, i64::from(MAX_SECS)) as u32, reason, by })
}

/// What the audit log keeps of a timeout: how long it was and is for, and how much was left of the
/// one that ended or was replaced. Always all of it, also where nothing changed: the same length
/// again is news.
fn lengths(was: i64, is: i64, left: Option<i64>) -> Vec<AuditChange> {
    let change = |field, old: i64, new: i64| {
        let secs = |n: i64| n.clamp(0, i64::from(MAX_SECS)).to_string();
        AuditChange { field, permission: Permissions::NONE, old: secs(old), new: secs(new) }
    };
    let left = left.map(|left| change(AuditField::TimeoutLeft, left, 0));
    std::iter::once(change(AuditField::Timeout, was, is)).chain(left).collect()
}

fn behind(by: By<'_>) -> AuditSubject {
    by.map_or_else(|| subject("", HOST), person)
}

/// `uid` as they're called now.
async fn named(db: &mut SqliteConnection, uid: &str) -> anyhow::Result<AuditSubject> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT nickname FROM users WHERE uid = ?").bind(uid).fetch_optional(db).await?;
    Ok(subject(uid, &row.map_or_else(String::new, |(nickname,)| nickname)))
}

impl Db {
    /// Times `uid` out from `at` on, in place of the timeout they're in, and returns the audit log's
    /// entry for it. `None` if there's no such member, or they're banned or own the server.
    pub async fn set_timeout(
        &self,
        uid: &str,
        secs: u32,
        reason: &str,
        by: By<'_>,
        at: i64,
    ) -> anyhow::Result<Option<AuditEntry>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let had: Option<(i64, i64)> =
            sqlx::query_as("SELECT until, secs FROM timeouts WHERE uid = ?").bind(uid).fetch_optional(&mut *tx).await?;
        let done = sqlx::query(
            "INSERT INTO timeouts (uid, until, secs, reason, by_uid, by_nickname)
             SELECT uid, ?, ?, ?, ?, ? FROM users
             WHERE uid = ? AND ban_reason IS NULL AND uid NOT IN (SELECT uid FROM server_owner)
             ON CONFLICT (uid) DO UPDATE SET until = excluded.until, secs = excluded.secs,
                 reason = excluded.reason, by_uid = excluded.by_uid, by_nickname = excluded.by_nickname",
        )
        .bind(at + i64::from(secs))
        .bind(i64::from(secs))
        .bind(reason)
        .bind(by.map(|by| &by.uid))
        .bind(by.map(|by| &by.nickname))
        .bind(uid)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(None);
        }
        let changes = lengths(had.map_or(0, |(_, secs)| secs), secs.into(), had.map(|(until, _)| until - at));
        let target = named(&mut tx, uid).await?;
        let mut logged = entry(behind(by), AuditKind::TimedOut, target);
        (logged.at, logged.reason, logged.changes) = (at, reason.to_owned(), changes);
        store(&mut *tx, &mut logged).await;
        tx.commit().await?;
        Ok(Some(logged))
    }

    /// Ends the timeout `uid` is in before its time, and returns the audit log's entry for it.
    /// `None` if they aren't in one.
    pub async fn lift_timeout(&self, uid: &str, by: By<'_>, at: i64) -> anyhow::Result<Option<AuditEntry>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<(i64, i64)> = sqlx::query_as("DELETE FROM timeouts WHERE uid = ? RETURNING until, secs")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?;
        let Some((until, secs)) = row else { return Ok(None) };
        let target = named(&mut tx, uid).await?;
        let mut logged = entry(behind(by), AuditKind::TimeoutLifted, target);
        (logged.at, logged.changes) = (at, lengths(secs, 0, Some(until - at)));
        store(&mut *tx, &mut logged).await;
        tx.commit().await?;
        Ok(Some(logged))
    }

    /// Ends every timeout whose time is up at `now`.
    pub async fn end_timeouts(&self, now: i64) -> anyhow::Result<()> {
        // Looked for first: mostly there are none, and then nothing has to be locked.
        let due: Vec<(String,)> = sqlx::query_as("SELECT uid FROM timeouts WHERE until <= ? ORDER BY until, uid")
            .bind(now)
            .fetch_all(&self.pool)
            .await?;
        for (uid,) in due {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            // Checked again: the host may just have ended it, or given them longer.
            let ended: Option<(i64, i64)> =
                sqlx::query_as("DELETE FROM timeouts WHERE uid = ? AND until <= ? RETURNING until, secs")
                    .bind(&uid)
                    .bind(now)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((until, secs)) = ended else { continue };
            let target = named(&mut tx, &uid).await?;
            let mut logged = entry(subject("", SERVER), AuditKind::TimeoutEnded, target);
            // When its time was up, though the server may have been off then.
            (logged.at, logged.changes) = (until, lengths(secs, 0, None));
            store(&mut *tx, &mut logged).await;
            tx.commit().await?;
        }
        Ok(())
    }

    async fn active_timeouts(&self) -> anyhow::Result<HashMap<String, Active>> {
        let rows: Vec<ActiveRow> = sqlx::query_as("SELECT uid, until, secs, reason, by_uid, by_nickname FROM timeouts")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(active).collect())
    }

    /// Up to `limit` timeouts, by UID, from the one after `after` on, as people who may time out
    /// see them.
    pub async fn timeouts(&self, after: Option<&str>, limit: usize) -> anyhow::Result<Vec<Timeout>> {
        let rows: Vec<ActiveRow> = sqlx::query_as(
            "SELECT uid, until, secs, reason, by_uid, by_nickname FROM timeouts
             WHERE uid > ? ORDER BY uid LIMIT ?",
        )
        .bind(after.unwrap_or(""))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::new();
        for (uid, t) in rows.into_iter().map(active) {
            out.extend(self.describe(uid, t, now()).await?);
        }
        Ok(out)
    }

    async fn describe(&self, uid: String, t: Active, now: i64) -> anyhow::Result<Option<Timeout>> {
        let row: Option<(String, Option<Vec<u8>>)> = sqlx::query_as("SELECT nickname, avatar FROM users WHERE uid = ?")
            .bind(&uid)
            .fetch_optional(&self.pool)
            .await?;
        let Some((nickname, avatar)) = row else { return Ok(None) };
        Ok(Some(Timeout {
            nickname,
            avatar: avatar.and_then(|a| a.try_into().ok()),
            roles: self.member_roles(&uid).await?,
            uid,
            secs: t.secs,
            left_secs: t.left(now),
            reason: t.reason,
            by: t.by,
        }))
    }
}

impl Ctx {
    /// The moderation powers `user` can use right now: none while they're timed out.
    pub fn acting_permissions(&self, user: &UserInfo) -> Permissions {
        if self.timeouts.is(&user.uid) { Permissions::NONE } else { user.permissions(&self.roles()) }
    }

    /// Whoever is on session `by`, if they may use the powers they have at `now`; otherwise why
    /// not. First ends what's run out and hears what the host did, so this and the checks after it
    /// go by who's timed out at that moment. Call with `role_lock` held.
    pub async fn moderator(&self, by: SessionId, now: i64) -> anyhow::Result<Result<UserInfo, String>> {
        self.sync_timeouts(now).await?;
        let Some(me) = self.hub.user(by) else { return Ok(Err("You're no longer connected.".into())) };
        Ok(match self.timeouts.refusal(&me.uid) {
            Some(why) => Err(why),
            None => Ok(me),
        })
    }

    /// Times the person `uid` out for whoever is on session `by`. Returns their nickname, or why
    /// not. Call with `role_lock` held.
    pub async fn time_out(
        &self,
        by: SessionId,
        uid: &str,
        secs: u32,
        reason: &str,
    ) -> anyhow::Result<Result<String, String>> {
        let at = now();
        let me = match self.moderator(by, at).await? {
            Ok(me) => me,
            Err(why) => return Ok(Err(why)),
        };
        let roles = self.roles();
        let rank = me.hierarchy(&roles);
        if !rank.perms.has(Permissions::TIMEOUT_MEMBERS) {
            return Ok(Err("You need the Time out members permission to do that.".into()));
        }
        if uid == me.uid {
            return Ok(Err("You can't time yourself out.".into()));
        }
        if !(MIN_SECS..=MAX_SECS).contains(&secs) {
            let (least, most) = (in_words(MIN_SECS), in_words(MAX_SECS));
            return Ok(Err(format!("A timeout lasts between {least} and {most}.")));
        }
        let Some(member) = self.db.member(uid).await? else {
            return Ok(Err("Nobody with that UID has been here.".into()));
        };
        let name = member.nickname;
        if self.is_owner(uid).await? {
            return Ok(Err(format!("{name} owns this server, so they can't be timed out.")));
        }
        if !rank.outranks_member(&Hierarchy::of(&roles, &member.roles)) {
            return Ok(Err(format!("{name} is ranked level with or above you, so you can't time them out.")));
        }
        if member.banned {
            return Ok(Err(format!("{name} is banned.")));
        }
        if self.db.leaves_no_admin(Without { member: Some(uid), ..Default::default() }).await? {
            return Ok(Err("That would leave nobody who can use the Administrator permission. Give it to someone \
                           else first."
                .into()));
        }
        let reason = bans::clean_reason(reason);
        {
            // Until it has started, so no webhook, app or command of theirs gets a last word in, nor
            // anything they were just sending.
            let _posting = self.integrations.hold().await;
            let _gate = self.timeouts.shard(uid).write().await;
            let _log = self.audit_lock.lock().await;
            let Some(logged) = self.db.set_timeout(uid, secs, &reason, Some(&me), at).await? else {
                // Only the host can have changed anything since the checks.
                return Ok(Err(format!("{name} can't be timed out any more.")));
            };
            let by = Some(BannedBy { uid: me.uid, nickname: me.nickname });
            self.apply(uid, Some(Active { until: at + i64::from(secs), secs, reason, by }), None, at);
            self.tell_logged(logged);
        }
        self.announce_timeout(uid, at).await?;
        Ok(Ok(name))
    }

    /// Ends the timeout `uid` is in for whoever is on session `by`. Returns their nickname (`None`
    /// if they aren't in one, or it just ran out), or why not. It takes outranking them, as with
    /// bans. Call with `role_lock` held.
    pub async fn lift_timeout(&self, by: SessionId, uid: &str) -> anyhow::Result<Result<Option<String>, String>> {
        let at = now();
        let me = match self.moderator(by, at).await? {
            Ok(me) => me,
            Err(why) => return Ok(Err(why)),
        };
        let roles = self.roles();
        let rank = me.hierarchy(&roles);
        if !rank.perms.has(Permissions::TIMEOUT_MEMBERS) {
            return Ok(Err("You need the Time out members permission to end a timeout.".into()));
        }
        let Some(member) = self.db.member(uid).await?.filter(|_| self.timeouts.is(uid)) else { return Ok(Ok(None)) };
        let name = member.nickname;
        if !rank.outranks_member(&Hierarchy::of(&roles, &member.roles)) {
            return Ok(Err(format!("{name} is ranked level with or above you, so you can't end their timeout.")));
        }
        let entry_sound = self.db.entry_sound(uid).await?;
        {
            let _log = self.audit_lock.lock().await;
            let Some(logged) = self.db.lift_timeout(uid, Some(&me), at).await? else { return Ok(Ok(None)) };
            self.apply(uid, None, entry_sound, at);
            self.tell_logged(logged);
        }
        self.announce_timeout(uid, at).await?;
        Ok(Ok(Some(name)))
    }

    /// Ends the timeouts whose time is up at `now`, and catches up with whatever the host changed.
    /// Call with `role_lock` held.
    pub async fn sync_timeouts(&self, now: i64) -> anyhow::Result<()> {
        self.db.end_timeouts(now).await?;
        // Before the timeouts are read, so that someone the host times out meanwhile isn't told of it:
        // that entry waits until the next time, when their timeout holds.
        let newest = self.db.newest_audit_entry().await;
        let stored = self.db.active_timeouts().await?;
        let known = self.timeouts.active.read().unwrap().clone();
        let mut changed: Vec<&String> =
            known.keys().chain(stored.keys()).filter(|uid| known.get(*uid) != stored.get(*uid)).collect();
        changed.sort();
        changed.dedup();
        for uid in changed {
            let entry_sound = self.db.entry_sound(uid).await?;
            {
                let _posting = self.integrations.hold().await;
                let _gate = self.timeouts.shard(uid).write().await;
                self.apply(uid, stored.get(uid).cloned(), entry_sound, now);
            }
            self.announce_timeout(uid, now).await?;
        }
        // As with whatever else is logged: that it can't be read stops nothing.
        let told = match newest {
            Ok(newest) => self.tell_what_the_host_did(newest).await,
            Err(e) => Err(e),
        };
        if let Err(e) = told {
            tracing::warn!("couldn't look at the audit log: {e:#}");
        }
        Ok(())
    }

    /// Makes `timeout` the one `uid` is in at `now`, or with `None`, lets them take part again. All
    /// at once, with nothing that can fail or be interrupted: from here on it holds.
    fn apply(&self, uid: &str, timeout: Option<Active>, entry_sound: Option<fireside_proto::SoundId>, now: i64) {
        let on = timeout.is_some();
        {
            let mut active = self.timeouts.active.write().unwrap();
            match timeout {
                Some(t) => active.insert(uid.to_owned(), t),
                None => active.remove(uid),
            };
        }
        self.hub.set_timed_out(uid, on, entry_sound);
        let own = self.timeouts.own(uid, now);
        for s in self.hub.sessions_of(uid) {
            // First, so they hear why their streams end.
            let _ = s.tx.send(ServerMsg::TimedOut(own.clone()));
            if on {
                self.video.stop_all(self, s.session, STREAM_ENDED);
            }
        }
    }

    /// Tells people who may time others out what became of `uid` at `now`.
    async fn announce_timeout(&self, uid: &str, now: i64) -> anyhow::Result<()> {
        let active = self.timeouts.active.read().unwrap().get(uid).cloned();
        let msg = match active {
            Some(t) => self.db.describe(uid.to_owned(), t, now).await?.map(ServerMsg::TimeoutSet),
            None => Some(ServerMsg::TimeoutEnded { uid: uid.to_owned() }),
        };
        if let Some(msg) = msg {
            self.hub.broadcast_if(&msg, |u| self.acting_permissions(u).has(Permissions::TIMEOUT_MEMBERS));
        }
        self.integrations.owner_changed(self, uid).await;
        Ok(())
    }
}

/// Ends timeouts as they run out, for as long as the server runs, and notices what the host does.
pub async fn run(ctx: Arc<Ctx>) {
    loop {
        let next = ctx.timeouts.active.read().unwrap().values().map(|t| t.until).min();
        let wait = next.map_or(WATCH_EVERY, |at| Duration::from_secs((at - now()).max(0) as u64).min(WATCH_EVERY));
        tokio::time::sleep(wait).await;
        let _guard = ctx.role_lock.lock().await;
        if let Err(e) = ctx.sync_timeouts(now()).await {
            tracing::warn!("couldn't look at timeouts: {e:#}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Reads a length like `30m`, `2h`, `1h30m`, `3d` or `1w`, in seconds.
pub fn parse_length(text: &str) -> Option<u32> {
    let (mut total, mut digits) = (0u32, String::new());
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return None,
        };
        let count: u32 = std::mem::take(&mut digits).parse().ok()?;
        total = total.checked_add(count.checked_mul(unit)?)?;
    }
    (digits.is_empty() && total > 0).then_some(total)
}

#[derive(Subcommand)]
pub enum TimeoutAction {
    /// Show who's timed out.
    List,
    /// Let someone read and listen, but not take part, for a while.
    Set {
        /// Their UID: "Copy identity UID" in their right-click menu in the app.
        // UIDs can start with a dash.
        #[arg(allow_hyphen_values = true)]
        uid: String,
        /// How long, e.g. 30m, 2h, 1h30m, 3d or 1w. A minute to four weeks.
        length: String,
        /// Shown to them, and to everyone who may time people out.
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// End someone's timeout.
    Lift {
        #[arg(allow_hyphen_values = true)]
        uid: String,
    },
}

/// `fireside-server timeout …`. A running server notices within [`WATCH_EVERY`].
pub async fn command(action: TimeoutAction, db: &Db) -> anyhow::Result<()> {
    // Those that ran out with the server off, or that it hasn't got to yet, are over.
    let at = now();
    db.end_timeouts(at).await?;
    let parse = |uid: &str| {
        let parsed = Uid::parse(uid.trim()).map(|uid| uid.to_string());
        parsed.ok_or_else(|| {
            anyhow::anyhow!(
                "'{uid}' isn't a UID. Use \"Copy identity UID\" in their right-click menu in the app: anyone can use \
                 any nickname"
            )
        })
    };
    match action {
        TimeoutAction::List => {
            let list = db.timeouts(None, usize::MAX).await?;
            if list.is_empty() {
                println!("Nobody is timed out.");
            }
            for t in list {
                let by = t.by.map_or("the host".to_owned(), |by| by.nickname);
                let why = if t.reason.is_empty() { String::new() } else { format!(": {}", t.reason) };
                println!("{} ({}), {} left, by {by}{why}", t.nickname, t.uid, in_words(t.left_secs));
            }
        }
        TimeoutAction::Set { uid, length, reason } => {
            let uid = parse(&uid)?;
            let secs = parse_length(&length).filter(|s| (MIN_SECS..=MAX_SECS).contains(s));
            let Some(secs) = secs else {
                anyhow::bail!("'{length}' isn't a length between a minute and four weeks, like 30m, 2h, 3d or 1w");
            };
            let Some(member) = db.member(&uid).await? else {
                anyhow::bail!("nobody with the UID {uid} has connected to this server");
            };
            let name = member.nickname;
            if db.set_timeout(&uid, secs, &bans::clean_reason(&reason), None, at).await?.is_none() {
                anyhow::bail!("{name} is banned or owns the server, so they can't be timed out");
            }
            println!("{name} is timed out for {}.", in_words(secs));
        }
        TimeoutAction::Lift { uid } => {
            let uid = parse(&uid)?;
            anyhow::ensure!(db.lift_timeout(&uid, None, at).await?.is_some(), "{uid} isn't timed out");
            println!("Their timeout is over.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
