//! Scheduled messages (see [`fireside_proto::scheduled`]): storage, and the loop that posts them
//! when they come due.

use std::sync::Arc;
use std::time::Duration;

use fireside_proto::{
    ChannelId, Permissions, RoleId, ScheduleFailure, ScheduledId, ScheduledText, ServerMsg, TextMessage,
    effective_permissions, mention,
};

use crate::Ctx;
use crate::db::{Db, Pings, now};

/// The loop looks again at least this often, so a clock change can't strand a message.
const MAX_SLEEP: Duration = Duration::from_secs(60);
/// Most due messages posted in one pass; the rest go on the next, straight after.
const BATCH: i64 = 100;
/// How long one waits if a moderator has to see it and has too many already.
const HELD_FULL_SECS: i64 = 60;

/// id, channel, body, pings, role pings, send_at, failure.
type Row = (i64, i64, String, String, String, i64, Option<String>);
/// Author uid, then a [`Row`].
type DueRow = (String, i64, i64, String, String, String, i64, Option<String>);

fn from_row((id, channel, body, pings, role_pings, send_at, failure): Row) -> ScheduledText {
    ScheduledText {
        id,
        channel,
        body,
        pings: pings.split_whitespace().map(str::to_owned).collect(),
        role_pings: role_pings.split_whitespace().filter_map(|id| id.parse().ok()).collect(),
        send_at,
        failed: failure.as_deref().and_then(ScheduleFailure::from_word),
    }
}

impl Db {
    /// Everything `uid` has scheduled, soonest first.
    pub async fn scheduled_for(&self, uid: &str) -> anyhow::Result<Vec<ScheduledText>> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, channel_id, body, pings, role_pings, send_at, failure FROM scheduled_messages
             WHERE author_uid = ? ORDER BY send_at, id",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    pub async fn scheduled_count(&self, uid: &str) -> anyhow::Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM scheduled_messages WHERE author_uid = ?")
            .bind(uid)
            .fetch_one(&self.pool)
            .await?;
        Ok(n)
    }

    pub async fn add_scheduled(
        &self,
        uid: &str,
        channel: ChannelId,
        body: &str,
        pings: &[String],
        role_pings: &[RoleId],
        send_at: i64,
    ) -> anyhow::Result<ScheduledId> {
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO scheduled_messages (author_uid, channel_id, body, pings, role_pings, send_at, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(uid)
        .bind(channel)
        .bind(body)
        .bind(pings.join(" "))
        .bind(role_pings.iter().map(i64::to_string).collect::<Vec<_>>().join(" "))
        .bind(send_at)
        .bind(now())
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    /// Deletes one of `uid`'s scheduled messages. False if there's no such message of theirs.
    pub async fn cancel_scheduled(&self, uid: &str, id: ScheduledId) -> anyhow::Result<bool> {
        let done = sqlx::query("DELETE FROM scheduled_messages WHERE id = ? AND author_uid = ?")
            .bind(id)
            .bind(uid)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// When the next waiting message is due, if any is.
    async fn next_scheduled(&self) -> anyhow::Result<Option<i64>> {
        let (at,): (Option<i64>,) = sqlx::query_as("SELECT MIN(send_at) FROM scheduled_messages WHERE failure IS NULL")
            .fetch_one(&self.pool)
            .await?;
        Ok(at)
    }

    /// Waiting messages due by `now`, oldest first, with their authors.
    async fn due_scheduled(&self, now: i64) -> anyhow::Result<Vec<(String, ScheduledText)>> {
        let rows: Vec<DueRow> = sqlx::query_as(
            "SELECT author_uid, id, channel_id, body, pings, role_pings, send_at, failure FROM scheduled_messages
             WHERE failure IS NULL AND send_at <= ? ORDER BY send_at, id LIMIT ?",
        )
        .bind(now)
        .bind(BATCH)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(uid, id, c, b, p, r, at, f)| (uid, from_row((id, c, b, p, r, at, f)))).collect())
    }

    /// Moves a waiting message to the channel's messages, in one transaction, so it can't be lost
    /// or posted twice. `None` if it's gone already (cancelled while it was being checked).
    async fn post_scheduled(
        &self,
        id: ScheduledId,
        channel: ChannelId,
        author: (&str, &str),
        body: &str,
        pings: Pings,
    ) -> anyhow::Result<Option<TextMessage>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if !take_scheduled(&mut tx, id).await? {
            return Ok(None);
        }
        let message = Self::store_message(&mut tx, channel, author, body, pings, None).await?;
        tx.commit().await?;
        Ok(Some(message))
    }

    async fn fail_scheduled(&self, id: ScheduledId, failure: ScheduleFailure) -> anyhow::Result<()> {
        sqlx::query("UPDATE scheduled_messages SET failure = ? WHERE id = ?")
            .bind(failure.word())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn postpone_scheduled(&self, id: ScheduledId, send_at: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE scheduled_messages SET send_at = ? WHERE id = ?")
            .bind(send_at)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// Sends `uid`'s whole list to every session of theirs.
pub async fn push_list(ctx: &Ctx, uid: &str) -> anyhow::Result<()> {
    let senders = ctx.hub.senders_for_uid(uid);
    if senders.is_empty() {
        return Ok(());
    }
    let list = ctx.db.scheduled_for(uid).await?;
    for tx in senders {
        let _ = tx.send(ServerMsg::ScheduledTexts(list.clone()));
    }
    Ok(())
}

/// Posts scheduled messages as they come due, for as long as the server runs.
pub async fn run(ctx: Arc<Ctx>) {
    loop {
        let wait = match post_due(&ctx).await.and(ctx.db.next_scheduled().await) {
            Ok(Some(at)) => Duration::from_secs((at - now()).clamp(0, MAX_SLEEP.as_secs() as i64) as u64),
            Ok(None) => MAX_SLEEP,
            Err(e) => {
                tracing::warn!("scheduled messages: {e:#}");
                MAX_SLEEP
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            // A message was scheduled; it may be due sooner than the one waited for.
            _ = ctx.scheduler.notified() => {}
        }
    }
}

/// Posts (or fails, or postpones) every message due now, and tells their authors. If something goes
/// wrong with one, it stays waiting and the others still go. Returns the first such error.
pub async fn post_due(ctx: &Ctx) -> anyhow::Result<()> {
    let mut result = Ok(());
    let mut authors: Vec<String> = Vec::new();
    for (uid, scheduled) in ctx.db.due_scheduled(now()).await? {
        let channel = scheduled.channel;
        let posted = post(ctx, &uid, scheduled).await;
        if posted.is_err() {
            // Or trying again would be too soon after this.
            ctx.slow_mode.forget(&uid, channel);
        }
        result = result.and(posted);
        if !authors.contains(&uid) {
            authors.push(uid);
        }
    }
    for uid in authors {
        result = result.and(push_list(ctx, &uid).await);
    }
    result
}

/// Takes a waiting message off the schedule, as part of `tx`. False if it's gone already.
pub(crate) async fn take_scheduled(tx: &mut sqlx::SqliteConnection, id: ScheduledId) -> anyhow::Result<bool> {
    let done =
        sqlx::query("DELETE FROM scheduled_messages WHERE id = ? AND failure IS NULL").bind(id).execute(tx).await?;
    Ok(done.rows_affected() > 0)
}

/// Checks one due message against its author's permissions now, and posts it if it may go.
async fn post(ctx: &Ctx, uid: &str, s: ScheduledText) -> anyhow::Result<()> {
    if ctx.db.ban_reason(uid).await?.is_some() {
        // Bans delete them; this one slipped in between.
        ctx.db.cancel_scheduled(uid, s.id).await?;
        return Ok(());
    }
    // Until it's posted, so a timeout doesn't start in between.
    let _gate = ctx.timeouts.gate(uid).await;
    if ctx.timeouts.is(uid) {
        return ctx.db.fail_scheduled(s.id, ScheduleFailure::TimedOut).await;
    }
    let channels = ctx.channels();
    let Some(channel) = channels.iter().find(|c| c.id == s.channel) else {
        return ctx.db.fail_scheduled(s.id, ScheduleFailure::ChannelGone).await;
    };
    let roles = ctx.roles();
    let member_roles = ctx.db.member_roles(uid).await?;
    // What they may do in that channel now: it may have been hidden or made read-only since.
    let here = channel.permissions(&roles, &member_roles);
    if !here.has(Permissions::VIEW_CHANNELS | Permissions::SEND_MESSAGES) {
        return ctx.db.fail_scheduled(s.id, ScheduleFailure::NoPermission).await;
    }
    let perms = effective_permissions(&roles, &member_roles);
    let exempt = here.has(Permissions::BYPASS_SLOW_MODE);
    if let Some((wait_ms, _)) = crate::slow_mode::check(ctx, uid, s.channel, exempt).await? {
        // Too soon after their last message here: it waits its turn, like they'd have to.
        let wait = i64::from(wait_ms.div_ceil(1000)).max(1);
        return ctx.db.postpone_scheduled(s.id, now() + wait).await;
    }
    let everyone = perms.has(Permissions::MENTION_EVERYONE);
    let mass = mention::mass(&s.body).filter(|_| everyone);
    let pings = Pings {
        people: crate::conn::checked_pings(ctx, &s.body, s.pings).await?,
        mass,
        roles: crate::conn::checked_role_pings(&s.body, s.role_pings, &roles, everyone),
        here: crate::reads::here(ctx, s.channel, uid, mass),
    };
    let words = ctx.held_for(perms, &s.body);
    let nickname = match ctx.hub.user_by_uid(uid) {
        Some(user) => user.nickname,
        None => ctx.db.member(uid).await?.map_or_else(|| uid.to_owned(), |m| m.nickname),
    };
    // The server's emoji go in by id, as they do when sent straight away.
    let body = fireside_proto::emoji::tag(&s.body, &ctx.config().custom_emoji());
    if !words.is_empty() {
        let (channel, nickname, body, words) = (s.channel, nickname.as_str(), body.as_str(), words.as_slice());
        let scheduled = Some(s.id);
        let new =
            crate::automod::New { channel, uid, nickname, body, pings, reply_to: None, files: &[], words, scheduled };
        if ctx.hold(new).await?.is_err() {
            // There's no room, so it stays where it is for now. It hasn't been sent, so it's not
            // what they have to wait after.
            ctx.slow_mode.forget(uid, channel);
            ctx.db.postpone_scheduled(s.id, now() + HELD_FULL_SECS).await?;
        }
        return Ok(());
    }
    let Some(message) = ctx.db.post_scheduled(s.id, s.channel, (uid, &nickname), &body, pings).await? else {
        return Ok(());
    };
    tracing::debug!(%uid, channel = s.channel, "posted scheduled message {}", s.id);
    ctx.broadcast_in(s.channel, &ServerMsg::Text(message));
    Ok(())
}

#[cfg(test)]
mod tests {
    use fireside_proto::{ChannelKind, ClientMsg, EVERYONE_ROLE, Role};

    use super::*;
    use crate::conn::tests::{Device, errors, general, server, slow_mode, texts};

    fn schedule(channel: ChannelId, body: &str, send_at: i64) -> ClientMsg {
        ClientMsg::ScheduleText { channel, body: body.into(), pings: Vec::new(), role_pings: Vec::new(), send_at }
    }

    fn lists(msgs: &[ServerMsg]) -> Vec<Vec<ScheduledText>> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::ScheduledTexts(list) => Some(list.clone()),
                _ => None,
            })
            .collect()
    }

    /// Moves every waiting message's time back so it's due now.
    async fn make_due(ctx: &Ctx) {
        sqlx::query("UPDATE scheduled_messages SET send_at = ?").bind(now()).execute(&ctx.db.pool).await.unwrap();
    }

    #[tokio::test]
    async fn posts_when_due_and_every_device_hears_of_it() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let mut phone = Device::connect(ctx, "alice", false).await;
        let mut laptop = Device::connect(ctx, "alice", false).await;
        let mut bob = Device::connect(ctx, "bob", false).await;
        let at = now() + 3600;
        phone.send(schedule(channel, "  good morning  ", at)).await;

        // Both of alice's devices see it waiting; nothing is posted yet.
        for device in [&mut phone, &mut laptop] {
            let got = lists(&device.received());
            assert_eq!(got.len(), 1);
            assert_eq!((got[0][0].body.as_str(), got[0][0].send_at, got[0][0].failed), ("good morning", at, None));
        }
        post_due(ctx).await.unwrap();
        assert!(texts(&bob.received()).is_empty());

        make_due(ctx).await;
        post_due(ctx).await.unwrap();
        assert_eq!(texts(&bob.received()), ["good morning"]);
        let mine = phone.received();
        assert_eq!(texts(&mine), ["good morning"]);
        assert_eq!(lists(&mine), [Vec::new()]);
        // It's in the history like any other message, under alice's name.
        let history = ctx.db.history(channel).await.unwrap();
        assert_eq!(history.last().map(|m| (m.author_uid.as_str(), m.body.as_str())), Some(("alice", "good morning")));
    }

    #[tokio::test]
    async fn one_that_couldnt_be_stored_is_posted_later_and_once() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let other = ctx.db.create_channel("other", ChannelKind::Text, None).await.unwrap();
        // Failing doesn't count as a post, which would hold the next try up.
        ctx.db.update_channel(channel, "general", Default::default(), "", 60).await.unwrap();
        ctx.channels_changed(None).await.unwrap();
        let mut alice = Device::connect(ctx, "alice", false).await;
        let mut bob = Device::connect(ctx, "bob", false).await;
        alice.send(schedule(channel, "stuck", now() + 600)).await;
        alice.send(schedule(other, "fine", now() + 600)).await;
        alice.received();
        sqlx::query(
            "CREATE TRIGGER no_room BEFORE INSERT ON messages WHEN new.body = 'stuck'
             BEGIN SELECT RAISE(ABORT, 'no room'); END",
        )
        .execute(&ctx.db.pool)
        .await
        .unwrap();

        make_due(ctx).await;
        assert!(post_due(ctx).await.is_err());
        // It's still waiting, and didn't hold up the one after it.
        assert_eq!(texts(&bob.received()), ["fine"]);
        let list = lists(&alice.received()).pop().unwrap();
        assert_eq!(list.iter().map(|s| (s.body.as_str(), s.failed)).collect::<Vec<_>>(), [("stuck", None)]);

        sqlx::query("DROP TRIGGER no_room").execute(&ctx.db.pool).await.unwrap();
        for _ in 0..2 {
            post_due(ctx).await.unwrap();
        }
        assert_eq!(texts(&bob.received()), ["stuck"]);
        assert_eq!(lists(&alice.received()), [Vec::new()]);
    }

    #[tokio::test]
    async fn refuses_bad_requests() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let mut alice = Device::connect(ctx, "alice", false).await;
        let soon = now() + 600;
        alice.send(schedule(channel, "   ", soon)).await;
        alice.send(schedule(9999, "hi", soon)).await;
        alice.send(schedule(channel, "hi", now() - 3600)).await;
        alice.send(schedule(channel, "hi", now() + 31 * 86_400)).await;
        let got = alice.received();
        assert_eq!(errors(&got).len(), 4, "{got:?}");
        assert!(lists(&got).is_empty());

        for i in 0..fireside_proto::scheduled::MAX_SCHEDULED {
            alice.send(schedule(channel, &format!("m{i}"), soon)).await;
        }
        alice.received();
        alice.send(schedule(channel, "one too many", soon)).await;
        assert_eq!(errors(&alice.received()).len(), 1);
    }

    #[tokio::test]
    async fn cancelling_is_yours_alone() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let mut alice = Device::connect(ctx, "alice", false).await;
        let mut bob = Device::connect(ctx, "bob", false).await;
        alice.send(schedule(channel, "hi", now() + 600)).await;
        let id = lists(&alice.received())[0][0].id;

        bob.send(ClientMsg::CancelScheduled { id }).await;
        assert_eq!(errors(&bob.received()).len(), 1);
        assert_eq!(ctx.db.scheduled_count("alice").await.unwrap(), 1);

        alice.send(ClientMsg::CancelScheduled { id }).await;
        assert_eq!(lists(&alice.received()), [Vec::new()]);
        make_due(ctx).await;
        post_due(ctx).await.unwrap();
        assert!(texts(&bob.received()).is_empty());
    }

    #[tokio::test]
    async fn fails_visibly_when_it_cant_be_posted() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let mut alice = Device::connect(ctx, "alice", false).await;
        let mut admin = Device::connect(ctx, "admin", true).await;
        let doomed = ctx.db.create_channel("doomed", ChannelKind::Text, None).await.unwrap();
        ctx.channels_changed(None).await.unwrap();
        alice.send(schedule(doomed, "into the void", now() + 600)).await;
        alice.send(schedule(channel, "muted", now() + 600)).await;
        admin.send(ClientMsg::Admin(fireside_proto::AdminAction::DeleteChannel { channel: doomed })).await;
        // Take Send messages away from @everyone.
        let roles = ctx.roles();
        let everyone: &Role = roles.iter().find(|r| r.id == EVERYONE_ROLE).unwrap();
        admin
            .send(ClientMsg::Admin(fireside_proto::AdminAction::UpdateRole {
                role: EVERYONE_ROLE,
                name: everyone.name.clone(),
                color: None,
                permissions: everyone.permissions.difference(Permissions::SEND_MESSAGES),
                hoist: false,
                mentionable: false,
                icon: None,
                color_end: None,
            }))
            .await;
        admin.received();
        alice.received();

        make_due(ctx).await;
        post_due(ctx).await.unwrap();
        assert!(texts(&admin.received()).is_empty());
        let list = lists(&alice.received()).pop().unwrap();
        let mut failures: Vec<_> = list.iter().map(|s| (s.body.as_str(), s.failed)).collect();
        failures.sort_by_key(|(body, _)| *body);
        assert_eq!(
            failures,
            [("into the void", Some(ScheduleFailure::ChannelGone)), ("muted", Some(ScheduleFailure::NoPermission))]
        );
        // Failed ones aren't tried again, and stay until cancelled.
        post_due(ctx).await.unwrap();
        assert!(lists(&alice.received()).is_empty());
        assert_eq!(ctx.db.next_scheduled().await.unwrap(), None);
        alice.send(ClientMsg::CancelScheduled { id: list[0].id }).await;
        assert_eq!(lists(&alice.received())[0].len(), 1);
    }

    #[tokio::test]
    async fn goes_by_the_channels_permissions_when_posted() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let mut alice = Device::connect(ctx, "alice", false).await;
        let mut admin = Device::connect(ctx, "admin", true).await;
        alice.send(schedule(channel, "read only now", now() + 600)).await;
        // The channel goes read-only for @everyone after it was scheduled.
        let send = Permissions::SEND_MESSAGES;
        let read_only = fireside_proto::AdminAction::SetChannelOverwrite {
            channel,
            role: EVERYONE_ROLE,
            change: send,
            allow: Permissions::NONE,
            deny: send,
        };
        admin.send(ClientMsg::Admin(read_only)).await;
        admin.received();
        alice.received();

        make_due(ctx).await;
        post_due(ctx).await.unwrap();
        assert!(texts(&admin.received()).is_empty());
        let list = lists(&alice.received()).pop().unwrap();
        assert_eq!(list[0].failed, Some(ScheduleFailure::NoPermission));
        // Nor can more be scheduled there.
        alice.send(schedule(channel, "again", now() + 600)).await;
        assert_eq!(errors(&alice.received()), ["you need the Send messages permission in #general to do that"]);
    }

    #[tokio::test]
    async fn waits_out_slow_mode() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let mut alice = Device::connect(ctx, "alice", false).await;
        let mut admin = Device::connect(ctx, "admin", true).await;
        admin.send(slow_mode(ctx, channel, 60)).await;
        alice
            .send(ClientMsg::SendText {
                channel,
                body: "now".into(),
                pings: Vec::new(),
                role_pings: Vec::new(),
                reply_to: None,
                attachments: Vec::new(),
            })
            .await;
        alice.send(schedule(channel, "later", now())).await;
        alice.received();
        admin.received();

        post_due(ctx).await.unwrap();
        assert!(texts(&admin.received()).is_empty());
        let list = lists(&alice.received()).pop().unwrap();
        assert!(list[0].send_at >= now() + 59, "postponed past the slow mode wait: {list:?}");
        assert_eq!(list[0].failed, None);
    }

    #[tokio::test]
    async fn bans_and_prunes_drop_them() {
        let t = server().await;
        let ctx = &t.ctx;
        let channel = general(ctx);
        let mut alice = Device::connect(ctx, "alice", false).await;
        alice.send(schedule(channel, "hi", now() + 600)).await;
        ctx.db.ban("alice", "bye").await.unwrap();
        assert_eq!(ctx.db.scheduled_count("alice").await.unwrap(), 0);

        ctx.db.upsert_user("carol", &[0; 32], "carol", 8).await.unwrap();
        ctx.db.add_scheduled("carol", channel, "hi", &[], &[], now() + 600).await.unwrap();
        sqlx::query("DELETE FROM users WHERE uid = 'carol'").execute(&ctx.db.pool).await.unwrap();
        assert_eq!(ctx.db.scheduled_count("carol").await.unwrap(), 0);
    }
}
