//! Kicking, banning and lifting bans (see [`fireside_proto::bans`]). The app and the IRC gateway
//! both come through here, so the same rules hold for both.
//!
//! Everything here runs with `role_lock` held, which role changes, ownership changes and the end
//! of every sign-in hold too. So the checks see the ranks as they are, and a ban lands either
//! before someone's session is registered, which then refuses them, or after, and ends it.

use std::collections::HashMap;

use fireside_proto::audit::{AuditEntry, AuditKind};
use fireside_proto::bans::{self, Ban, BannedBy};
use fireside_proto::{Hierarchy, Permissions, Role, RoleId, ServerMsg, SessionId, UserInfo};

use crate::Ctx;
use crate::audit::{entry, person, subject};
use crate::conn::close_soon;
use crate::db::{Db, Without, now};

/// uid, nickname, avatar, ban_reason, banned_at, banned_by, banned_by_nickname.
type BanRow = (String, String, Option<Vec<u8>>, String, Option<i64>, Option<String>, Option<String>);

impl Db {
    /// Bans `uid`, unless they're banned already or own the server, which the host may have just
    /// changed. True if it did.
    pub async fn ban_by(&self, uid: &str, reason: &str, by: Option<(&str, &str)>) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let done = sqlx::query(
            "UPDATE users SET ban_reason = ?, banned_at = ?, banned_by = ?, banned_by_nickname = ?
             WHERE uid = ? AND ban_reason IS NULL AND uid NOT IN (SELECT uid FROM server_owner)",
        )
        .bind(reason)
        .bind(now())
        .bind(by.map(|(uid, _)| uid))
        .bind(by.map(|(_, nickname)| nickname))
        .bind(uid)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        // What they left waiting for people goes too, so it neither arrives nor takes up room.
        for query in
            ["DELETE FROM direct_messages WHERE sender_uid = ?", "DELETE FROM scheduled_messages WHERE author_uid = ?"]
        {
            sqlx::query(query).bind(uid).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    #[cfg(test)]
    pub async fn ban(&self, uid: &str, reason: &str) -> anyhow::Result<()> {
        anyhow::ensure!(self.ban_by(uid, reason, None).await?, "{uid} wasn't banned");
        Ok(())
    }

    /// Lifts a ban. False if the identity wasn't banned.
    pub async fn unban(&self, uid: &str) -> anyhow::Result<bool> {
        let done = sqlx::query(
            "UPDATE users SET ban_reason = NULL, banned_at = NULL, banned_by = NULL, banned_by_nickname = NULL
             WHERE uid = ? AND ban_reason IS NOT NULL",
        )
        .bind(uid)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Up to `limit` bans, by UID, from the one after `after` on.
    pub async fn bans(&self, after: Option<&str>, limit: usize) -> anyhow::Result<Vec<Ban>> {
        let rows: Vec<BanRow> = sqlx::query_as(
            "SELECT uid, nickname, avatar, ban_reason, banned_at, banned_by, banned_by_nickname FROM users
             WHERE ban_reason IS NOT NULL AND uid > ? ORDER BY uid LIMIT ?",
        )
        .bind(after.unwrap_or(""))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        let grants: Vec<(String, RoleId)> = sqlx::query_as(
            "SELECT m.uid, m.role_id FROM member_roles m JOIN users u ON u.uid = m.uid
             WHERE u.ban_reason IS NOT NULL ORDER BY m.role_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut roles: HashMap<String, Vec<RoleId>> = HashMap::new();
        for (uid, role) in grants {
            roles.entry(uid).or_default().push(role);
        }
        Ok(rows
            .into_iter()
            .map(|row| {
                let held = roles.remove(&row.0).unwrap_or_default();
                ban_from_row(row, held)
            })
            .collect())
    }

    /// The ban on `uid`, if they're banned.
    pub async fn ban_of(&self, uid: &str) -> anyhow::Result<Option<Ban>> {
        let row: Option<BanRow> = sqlx::query_as(
            "SELECT uid, nickname, avatar, ban_reason, banned_at, banned_by, banned_by_nickname FROM users
             WHERE ban_reason IS NOT NULL AND uid = ?",
        )
        .bind(uid)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(ban_from_row(row, self.member_roles(uid).await?)))
    }
}

fn ban_from_row(row: BanRow, roles: Vec<RoleId>) -> Ban {
    let (uid, nickname, avatar, reason, at, by, by_nickname) = row;
    Ban {
        uid,
        nickname,
        avatar: avatar.and_then(|a| a.try_into().ok()),
        roles,
        // Older servers stored their own words for no reason, and line breaks if any were typed.
        reason: bans::clean_reason(bans::given(&reason).unwrap_or_default()),
        at,
        by: by.map(|uid| BannedBy { uid, nickname: by_nickname.unwrap_or_default() }),
    }
}

/// `reason` for a client on protocol `version`: older ones expect words even where none were given.
pub fn reason_for(reason: String, banned: bool, version: u32) -> String {
    match bans::given(&reason) {
        Some(given) => bans::clean_reason(given),
        None if version >= bans::SINCE => String::new(),
        None => if banned { bans::BANNED } else { bans::KICKED }.to_owned(),
    }
}

/// `what`, with the reason if there is one: "Banned: spam".
pub fn with_reason(what: &str, reason: &str) -> String {
    match bans::given(reason) {
        Some(given) => format!("{what}: {}", bans::clean_reason(given)),
        None => what.to_owned(),
    }
}

/// Why `me` may not do `what` to someone called `name` holding `held`, if so. Rank and permission
/// only.
fn outranked(me: &Hierarchy, roles: &[Role], held: &[RoleId], name: &str, what: &str) -> Option<String> {
    (!me.outranks_member(&Hierarchy::of(roles, held)))
        .then(|| format!("{name} is ranked level with or above you, so you can't {what}."))
}

impl Ctx {
    /// Kicks (or with `ban`, bans) the person `uid` for whoever is on session `by`. Returns their
    /// nickname, or why not. Call with `role_lock` held.
    pub async fn remove_member(
        &self,
        by: SessionId,
        uid: &str,
        reason: &str,
        ban: bool,
    ) -> anyhow::Result<Result<String, String>> {
        let (need, label, verb, done) = if ban {
            (Permissions::BAN_MEMBERS, "Ban members", "ban", "banned")
        } else {
            (Permissions::KICK_MEMBERS, "Kick members", "kick", "kicked")
        };
        let roles = self.roles();
        let Some(me) = self.hub.user(by) else { return Ok(Err("You're no longer connected.".into())) };
        let rank = me.hierarchy(&roles);
        if !rank.perms.has(need) {
            return Ok(Err(format!("You need the {label} permission to {verb}.")));
        }
        if uid == me.uid {
            return Ok(Err(format!("You can't {verb} yourself.")));
        }
        // Online, the hub has their name and roles; offline, the database does.
        let (name, held) = match (self.hub.user_by_uid(uid), ban) {
            (Some(user), _) => (user.nickname, user.roles),
            (None, false) => return Ok(Err("They've already left.".into())),
            (None, true) => match self.db.member(uid).await? {
                Some(m) if m.banned => return Ok(Err(format!("{} is already banned.", m.nickname))),
                Some(m) => (m.nickname, m.roles),
                None => return Ok(Err("Nobody with that UID has been here.".into())),
            },
        };
        let owner = || format!("{name} owns this server, so they can't be {done}.");
        if self.is_owner(uid).await? {
            return Ok(Err(owner()));
        }
        if let Some(why) = outranked(&rank, &roles, &held, &name, &format!("{verb} them")) {
            return Ok(Err(why));
        }
        let reason = bans::clean_reason(reason);
        if !ban {
            if !self.expel(uid, &reason, false) {
                return Ok(Err("They've already left.".into()));
            }
            self.log_removal(&me, AuditKind::Kick, uid, &name, reason).await;
            return Ok(Ok(name));
        }
        let without = Without { member: Some(uid), ..Default::default() };
        if self.db.admin_count(without).await? == 0 && self.db.admin_count(Without::default()).await? > 0 {
            return Ok(Err(
                "That would leave nobody with the Administrator permission. Give it to someone else first.".into(),
            ));
        }
        // Until they're out, so no webhook, app or command of theirs gets a last word in.
        let posting = self.integrations.hold().await;
        if !self.db.ban_by(uid, &reason, Some((&me.uid, &me.nickname))).await? {
            // Only the host can have changed anything since the checks.
            return Ok(Err(owner()));
        }
        // Before anything that can fail: from here on they're banned.
        self.expel(uid, &reason, true);
        drop(posting);
        self.drop_held_of(uid).await?;
        // What they sent people privately goes, as the messages do.
        self.attachments.sweep_soon();
        self.log_removal(&me, AuditKind::Ban, uid, &name, reason).await;
        self.announce_ban_change(uid).await?;
        Ok(Ok(name))
    }

    /// Lifts the ban on `uid` for whoever is on session `by`. Returns their nickname (`None` if
    /// they aren't banned), or why not. Call with `role_lock` held.
    ///
    /// It takes outranking them, as banning them does. They come back with the roles they had, so
    /// otherwise a moderator could undo an administrator's decision about another moderator, or
    /// hand powers back that they couldn't give out themselves.
    pub async fn lift_ban(&self, by: SessionId, uid: &str) -> anyhow::Result<Result<Option<String>, String>> {
        let roles = self.roles();
        let Some(me) = self.hub.user(by) else { return Ok(Err("You're no longer connected.".into())) };
        let rank = me.hierarchy(&roles);
        if !rank.perms.has(Permissions::BAN_MEMBERS) {
            return Ok(Err("You need the Ban members permission to lift a ban.".into()));
        }
        let Some(member) = self.db.member(uid).await?.filter(|m| m.banned) else { return Ok(Ok(None)) };
        if let Some(why) = outranked(&rank, &roles, &member.roles, &member.nickname, "lift their ban") {
            return Ok(Err(why));
        }
        if !self.db.unban(uid).await? {
            return Ok(Ok(None));
        }
        self.log_removal(&me, AuditKind::Unban, uid, &member.nickname, String::new()).await;
        self.announce_ban_change(uid).await?;
        Ok(Ok(Some(member.nickname)))
    }

    /// Notes in the audit log that `me` kicked, banned or unbanned someone.
    async fn log_removal(&self, me: &UserInfo, kind: AuditKind, uid: &str, name: &str, reason: String) {
        let _guard = self.audit_lock.lock().await;
        self.log_action(AuditEntry { reason, ..entry(person(me), kind, subject(uid, name)) }).await;
    }

    /// Ends every session of `uid`, telling each why. They're out at once: gone from the member
    /// list, voice and their streams, and anything they still send does nothing. The connections
    /// close a moment later, so they hear it. False if they had none.
    fn expel(&self, uid: &str, reason: &str, banned: bool) -> bool {
        let sessions = self.hub.sessions_of(uid);
        let any = !sessions.is_empty();
        // All told first: another of their devices leaving isn't news to them.
        for s in &sessions {
            let _ = s.tx.send(ServerMsg::Kicked { reason: reason.to_owned(), banned });
        }
        for s in &sessions {
            self.hub.remove(s.session);
        }
        // Then their streams, and them from other people's. Whatever they were just starting or
        // about to watch finds them gone from voice, or is found here. (Someone who disconnects has
        // nothing more to start, so there the order doesn't matter.)
        for s in sessions {
            self.video.moved(self, s.session, None);
            close_soon(s.conn, b"removed by an admin");
        }
        any
    }

    /// Tells everyone's member lists that `uid` was just banned or may come back, and people who
    /// may ban the rest.
    async fn announce_ban_change(&self, uid: &str) -> anyhow::Result<()> {
        let Some(member) = self.db.member(uid).await? else { return Ok(()) };
        self.announce_member(&member);
        let msg = match self.db.ban_of(uid).await? {
            Some(ban) => ServerMsg::BanAdded(ban),
            None => ServerMsg::BanLifted { uid: uid.to_owned() },
        };
        let roles = self.roles();
        self.hub.broadcast_if(&msg, |u| u.permissions(&roles).has(Permissions::BAN_MEMBERS));
        self.integrations.ban_changed(self, uid).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::video::{ShareRequest, ShareSource};
    use fireside_proto::{AdminAction, ChannelKind, ClientMsg, RejectReason, SealedDm};

    use super::*;
    use crate::conn::tests::{Device, Server, general, say, server};

    /// The Administrator role the first migration makes.
    const ADMIN_ROLE: RoleId = 1;

    async fn role(ctx: &Ctx, name: &str, permissions: Permissions) -> RoleId {
        let id = ctx.db.create_role(name, None, permissions, false, false).await.unwrap();
        ctx.reload_roles().await.unwrap();
        id
    }

    /// Someone who was here before and is offline.
    async fn away(ctx: &std::sync::Arc<Ctx>, uid: &str, roles: &[RoleId]) {
        Device::with_roles(ctx, uid, roles).await.disconnect();
    }

    fn kick(device: &Device, reason: &str) -> ClientMsg {
        ClientMsg::Admin(AdminAction::Kick { session: device.session(), reason: reason.into() })
    }

    fn ban(uid: &str, reason: &str) -> ClientMsg {
        ClientMsg::Admin(AdminAction::BanMember { uid: uid.into(), reason: reason.into() })
    }

    fn unban(uid: &str) -> ClientMsg {
        ClientMsg::Admin(AdminAction::Unban { uid: uid.into() })
    }

    /// What `msg` got `device` back as errors.
    async fn refused(device: &mut Device, msg: ClientMsg) -> Vec<String> {
        device.received();
        device.send(msg).await;
        let error = |m| if let ServerMsg::Error { message } = m { Some(message) } else { None };
        device.received().into_iter().filter_map(error).collect()
    }

    fn removals(device: &mut Device) -> Vec<(String, bool)> {
        let removal = |m| if let ServerMsg::Kicked { reason, banned } = m { Some((reason, banned)) } else { None };
        device.received().into_iter().filter_map(removal).collect()
    }

    async fn banned(s: &Server, uid: &str) -> bool {
        s.ctx.db.ban_reason(uid).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn a_kick_ends_every_session_at_once_and_lets_them_back() {
        let s = server().await;
        let lounge = s.ctx.db.create_channel("Lounge", ChannelKind::Voice, None).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut pc = Device::connect(&s.ctx, "ash", false).await;
        let mut phone = Device::connect(&s.ctx, "ash", false).await;
        pc.send(ClientMsg::JoinVoice { channel: lounge }).await;
        let request =
            ShareRequest { source: ShareSource::Screen, width: 1280, height: 720, fps: 30, sound: false, av1: false };
        s.ctx.video.start_unlinked(&s.ctx, (pc.session(), 0), request).unwrap();
        let live = |msgs: Vec<ServerMsg>| {
            msgs.into_iter()
                .filter_map(|m| if let ServerMsg::VideoStreams(v) = m { Some(v.len()) } else { None })
                .next_back()
        };
        assert_eq!(live(admin.received()), Some(1), "sharing");

        admin.send(kick(&phone, " too\nloud \u{202E}")).await;
        for device in [&mut pc, &mut phone] {
            assert_eq!(removals(device), [("too loud".to_owned(), false)]);
        }
        // Gone at once, with their stream, though the connections take a moment to close.
        assert!(s.ctx.hub.sessions_of("ash").is_empty());
        let told = admin.received();
        assert!(!told.iter().any(|m| matches!(m, ServerMsg::Kicked { .. })), "{told:?}");
        assert_eq!(live(told), Some(0), "the stream ended");
        // What's said now doesn't reach them, in a voice channel's chat either, and what they still
        // send does nothing and isn't answered.
        admin.send(say(lounge, "they've gone")).await;
        admin.send(say(general, "they've gone")).await;
        admin.received();
        pc.send(ClientMsg::JoinVoice { channel: lounge }).await;
        for channel in [lounge, general] {
            pc.send(say(channel, "still here")).await;
            pc.send(ClientMsg::Typing { channel }).await;
            pc.send(ClientMsg::FetchHistory { channel }).await;
            assert_eq!(s.ctx.db.history(channel).await.unwrap().len(), 1, "only the admin's");
        }
        let sealed = SealedDm { format: 1, nonce: [0; 24], ciphertext: vec![0; 64] };
        pc.send(ClientMsg::SendDm { to: "admin".into(), sealed, attachments: Vec::new() }).await;
        pc.send(ClientMsg::FetchMembers).await;
        assert_eq!((pc.received(), phone.received()), (vec![], vec![]));
        assert_eq!(admin.received(), []);

        assert!(!banned(&s, "ash").await);
        let back = Device::connect(&s.ctx, "ash", false).await;
        admin.send(kick(&back, "")).await;
        // Nobody to kick any more.
        assert_eq!(refused(&mut admin, kick(&back, "")).await, ["They've already left."]);
    }

    const SHARE: ShareRequest =
        ShareRequest { source: ShareSource::Screen, width: 1280, height: 720, fps: 30, sound: true, av1: false };

    /// Their streams end, sound included, and they stop watching and hearing other people's. All they
    /// hear is that they're out.
    #[tokio::test]
    async fn someone_removed_from_a_call_hears_only_that() {
        for banned in [false, true] {
            let s = server().await;
            let lounge = s.ctx.channels().iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
            let mut admin = Device::connect(&s.ctx, "admin", true).await;
            let mut ash = Device::connect(&s.ctx, "ash", false).await;
            for device in [&mut admin, &mut ash] {
                device.send(ClientMsg::JoinVoice { channel: lounge }).await;
                s.ctx.video.start_unlinked(&s.ctx, (device.session(), 0), SHARE).unwrap();
            }
            s.ctx.video.watch_unlinked(&s.ctx, ash.session(), (admin.session(), 0)).unwrap();
            s.ctx.video.watch_unlinked(&s.ctx, admin.session(), (ash.session(), 0)).unwrap();
            ash.received();
            admin.received();
            let (theirs, admins) = ((ash.session(), 0), (admin.session(), 0));
            let heard_by = |key| s.ctx.video.heard_by(&s.ctx, key);
            assert_eq!((heard_by(theirs), heard_by(admins)), (vec![admin.session()], vec![ash.session()]));

            admin.send(if banned { ban("ash", "bye") } else { kick(&ash, "bye") }).await;
            assert_eq!((heard_by(theirs), heard_by(admins)), (vec![], vec![]));
            let left = s.ctx.video.streams();
            assert!(left.len() == 1 && left[0].session == admin.session() && left[0].viewers.is_empty(), "{left:?}");
            assert_eq!(ash.received(), [ServerMsg::Kicked { reason: "bye".into(), banned }]);
            let told = admin.received().into_iter().rev().find_map(|m| match m {
                ServerMsg::VideoStreams(list) => Some(list),
                _ => None,
            });
            assert_eq!(told, Some(left), "everyone else knows");
        }
    }

    /// A stream they start, or one they begin to watch, at the very moment they're removed doesn't
    /// outlast them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nothing_on_video_starts_while_someone_is_removed() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let s = server().await;
        let lounge = s.ctx.channels().iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(ClientMsg::JoinVoice { channel: lounge }).await;
        let theirs = (admin.session(), 0);
        s.ctx.video.start_unlinked(&s.ctx, theirs, SHARE).unwrap();
        for round in 0..150 {
            let mut ash = Device::connect(&s.ctx, "ash", false).await;
            ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
            let (ctx, session, over) = (s.ctx.clone(), ash.session(), std::sync::Arc::new(AtomicBool::new(false)));
            let busy = std::thread::spawn({
                let over = over.clone();
                move || {
                    while !over.load(Relaxed) {
                        let _ = ctx.video.start_unlinked(&ctx, (session, 0), SHARE);
                        let _ = ctx.video.watch_unlinked(&ctx, session, theirs);
                    }
                }
            });
            while s.ctx.video.streams().len() < 2 {
                std::thread::yield_now();
            }
            s.ctx.expel("ash", "", false);
            over.store(true, Relaxed);
            busy.join().unwrap();
            let left = s.ctx.video.streams();
            assert!(left.len() == 1 && left[0].viewers.is_empty(), "round {round}: {left:?}");
            admin.received();
        }
    }

    #[tokio::test]
    async fn a_ban_works_offline_and_outlasts_a_restart() {
        let mut s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        away(&s.ctx, "ash", &[]).await;
        assert_eq!(refused(&mut admin, ban("ash", "  spam\r\nlinks ")).await, [""; 0]);
        assert_eq!(refused(&mut admin, ban("ash", "again")).await, ["ash is already banned."]);
        assert_eq!(refused(&mut admin, ban("stranger", "")).await, ["Nobody with that UID has been here."]);

        s.restart().await;
        // Knocking again changes nothing, not even their name in the list.
        let knock = s.ctx.db.upsert_user("ash", &[0; 32], "innocent", 9).await.unwrap();
        assert_eq!(knock.ban.as_deref(), Some("spam links"));
        let bans = s.ctx.db.bans(None, 10).await.unwrap();
        let [ban] = bans.as_slice() else { panic!("{bans:?}") };
        assert_eq!((ban.uid.as_str(), ban.nickname.as_str(), ban.reason.as_str()), ("ash", "ash", "spam links"));
        assert_eq!(ban.by, Some(BannedBy { uid: "admin".into(), nickname: "admin".into() }));
        assert!(now() - ban.at.unwrap() < 60);
    }

    #[tokio::test]
    async fn nobody_removes_the_owner_until_the_host_says_so() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        // Holding no roles, so the administrator outranks them.
        let mut owner = Device::connect(&s.ctx, "owner", false).await;
        s.ctx.db.set_owner(Some("owner")).await.unwrap();
        assert_eq!(refused(&mut admin, kick(&owner, "")).await, ["owner owns this server, so they can't be kicked."]);
        let by_session = ClientMsg::Admin(AdminAction::Ban { session: owner.session(), reason: String::new() });
        for msg in [ban("owner", ""), by_session] {
            assert_eq!(refused(&mut admin, msg).await, ["owner owns this server, so they can't be banned."]);
        }
        assert_eq!(removals(&mut owner), []);
        // Nor offline, nor by anything that skips the checks above.
        owner.disconnect();
        assert_eq!(refused(&mut admin, ban("owner", "")).await.len(), 1);
        assert!(!s.ctx.db.ban_by("owner", "", None).await.unwrap() && !banned(&s, "owner").await);

        s.ctx.db.set_owner(None).await.unwrap();
        assert_eq!(refused(&mut admin, ban("owner", "")).await, [""; 0]);
        assert!(banned(&s, "owner").await);
    }

    #[tokio::test]
    async fn it_takes_the_permission_and_the_rank_as_they_are_now() {
        let s = server().await;
        let mods = role(&s.ctx, "Mods", Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS).await;
        let _admin = Device::connect(&s.ctx, "admin", true).await;
        let mut brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
        let mut other = Device::with_roles(&s.ctx, "other", &[mods]).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        away(&s.ctx, "gone", &[ADMIN_ROLE]).await;

        assert_eq!(refused(&mut ash, kick(&brock, "")).await, ["You need the Kick members permission to kick."]);
        assert_eq!(refused(&mut ash, ban("brock", "")).await, ["You need the Ban members permission to ban."]);
        let mut phone = Device::with_roles(&s.ctx, "brock", &[mods]).await;
        let myself = kick(&phone, "");
        assert_eq!(refused(&mut brock, myself).await, ["You can't kick yourself."]);
        assert_eq!(refused(&mut brock, ban("brock", "")).await, ["You can't ban yourself."]);
        for uid in ["other", "gone"] {
            let why = format!("{uid} is ranked level with or above you, so you can't ban them.");
            assert_eq!(refused(&mut brock, ban(uid, "")).await, [why]);
        }
        // They're promoted while brock has the dialog open...
        s.ctx.hub.update_identity("ash", |u| u.roles = vec![mods]);
        assert_eq!(refused(&mut brock, kick(&ash, "")).await.len(), 1);
        // ...and brock loses the role after they lose theirs.
        s.ctx.hub.update_identity("ash", |u| u.roles.clear());
        s.ctx.hub.update_identity("brock", |u| u.roles.clear());
        assert_eq!(refused(&mut brock, ban("ash", "")).await, ["You need the Ban members permission to ban."]);
        for device in [&mut ash, &mut other, &mut phone] {
            assert_eq!(removals(device), []);
        }
        assert!(s.ctx.db.bans(None, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_last_administrator_cant_be_banned() {
        let s = server().await;
        // Ranked above the Administrator role, without that permission.
        let boss = role(&s.ctx, "Boss", Permissions::BAN_MEMBERS).await;
        s.ctx.db.move_role(boss, 2).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut boss = Device::with_roles(&s.ctx, "boss", &[boss]).await;
        away(&s.ctx, "admin", &[ADMIN_ROLE]).await;
        let why = refused(&mut boss, ban("admin", "")).await;
        assert!(why.len() == 1 && why[0].contains("nobody with the Administrator permission"), "{why:?}");
        away(&s.ctx, "second", &[ADMIN_ROLE]).await;
        assert_eq!(refused(&mut boss, ban("admin", "")).await, [""; 0]);
        assert_eq!(refused(&mut boss, ban("second", "")).await.len(), 1, "now the last");
    }

    #[tokio::test]
    async fn lifting_a_ban_takes_the_permission_and_outranking_them() {
        let s = server().await;
        let mods = role(&s.ctx, "Mods", Permissions::BAN_MEMBERS).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        away(&s.ctx, "jessie", &[mods]).await;
        assert_eq!(refused(&mut admin, ban("jessie", "spam")).await, [""; 0]);

        assert_eq!(refused(&mut ash, unban("jessie")).await, ["You need the Ban members permission to lift a ban."]);
        let level = "jessie is ranked level with or above you, so you can't lift their ban.";
        assert_eq!(refused(&mut brock, unban("jessie")).await, [level]);
        assert_eq!(refused(&mut brock, unban("ash")).await, ["They aren't banned."]);
        assert!(banned(&s, "jessie").await);

        assert_eq!(refused(&mut admin, unban("jessie")).await, [""; 0]);
        assert!(!banned(&s, "jessie").await);
        assert_eq!(s.ctx.db.member_roles("jessie").await.unwrap(), [mods], "they keep their roles");
        // The next ban starts clean.
        s.ctx.db.ban_by("jessie", "", None).await.unwrap();
        let ban = s.ctx.db.ban_of("jessie").await.unwrap().unwrap();
        assert_eq!((ban.reason.as_str(), ban.by), ("", None));
    }

    /// Everyone hears that someone's gone or may be back, but only people who may ban hear why.
    #[tokio::test]
    async fn only_people_who_may_ban_hear_the_reason() {
        let s = server().await;
        let mods = role(&s.ctx, "Mods", Permissions::BAN_MEMBERS).await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut brock = Device::with_roles(&s.ctx, "brock", &[mods]).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        for device in [&mut admin, &mut brock, &mut misty, &mut ash] {
            device.received();
        }
        admin.send(ban("ash", "sekrit")).await;
        assert_eq!(removals(&mut ash), [("sekrit".to_owned(), true)]);
        let member = |msgs: &[ServerMsg]| {
            msgs.iter().find_map(|m| if let ServerMsg::MemberUpdated(m) = m { Some(m.clone()) } else { None }).unwrap()
        };
        for (device, hears) in [(&mut admin, true), (&mut brock, true), (&mut misty, false)] {
            let msgs = device.received();
            assert_eq!(msgs.iter().any(|m| matches!(m, ServerMsg::BanAdded(b) if b.reason == "sekrit")), hears);
            assert_eq!(format!("{msgs:?}").contains("sekrit"), hears);
            assert!(member(&msgs).banned);
        }
        // The list too.
        assert_eq!(refused(&mut misty, ClientMsg::FetchBans { after: None }).await.len(), 1);
        misty.send(ClientMsg::FetchUser { uid: "ash".into() }).await;
        assert!(!format!("{:?}", misty.received()).contains("sekrit"));

        brock.send(unban("ash")).await;
        for (device, hears) in [(&mut admin, true), (&mut brock, true), (&mut misty, false)] {
            let msgs = device.received();
            assert_eq!(msgs.iter().any(|m| matches!(m, ServerMsg::BanLifted { uid } if uid == "ash")), hears);
            assert!(!member(&msgs).banned);
        }
    }

    #[tokio::test]
    async fn the_list_comes_in_pages_with_older_bans_in_it() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let total = bans::BANS_PAGE + 3;
        for i in 0..total {
            let uid = format!("u{i:04}");
            // As a server from before these details stored them.
            sqlx::query(
                "INSERT INTO users (uid, public_key, nickname, first_seen, last_seen, ban_reason)
                 VALUES (?, x'00', ?, 1, 1, ?)",
            )
            .bind(&uid)
            .bind(&uid)
            .bind(["banned by an admin", "two\nlines"][i % 2])
            .execute(&s.ctx.db.pool)
            .await
            .unwrap();
        }
        let (mut after, mut listed) = (None, Vec::new());
        loop {
            admin.received();
            admin.send(ClientMsg::FetchBans { after: after.clone() }).await;
            let Some(ServerMsg::Bans { after: answers, bans, next }) = admin.received().pop() else { panic!() };
            assert_eq!(answers, after);
            listed.extend(bans);
            after = next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(listed.len(), total);
        assert!(listed.is_sorted_by(|a, b| a.uid < b.uid), "each once");
        assert_eq!((listed[0].reason.as_str(), listed[1].reason.as_str()), ("", "two lines"));
        assert_eq!((listed[0].at, &listed[0].by), (None, &None));
    }

    #[test]
    fn older_clients_are_still_told_something() {
        let old = bans::SINCE - 1;
        assert_eq!(reason_for(String::new(), true, old), "banned by an admin");
        assert_eq!(reason_for(String::new(), false, old), "kicked by an admin");
        assert_eq!(reason_for("spam".into(), true, old), "spam");
        // What an older server stored for no reason.
        assert_eq!(reason_for("banned by an admin".into(), true, bans::SINCE), "");
        assert_eq!(with_reason("Banned", "banned by an admin"), "Banned");
        assert_eq!(with_reason("Banned", "a\r\nQUIT"), "Banned: a QUIT");
    }

    /// Older apps would skip the ban list's messages as unknown, so they aren't sent them.
    #[tokio::test]
    async fn older_clients_hear_only_what_they_know() {
        for version in [fireside_proto::VOICE_CHAT_SINCE - 1, fireside_proto::integration::SINCE - 1, bans::SINCE - 1] {
            let s = server().await;
            let mut admin = Device::connect(&s.ctx, "admin", true).await;
            let mut old = Device::connect(&s.ctx, "old", true).await.speaking(version);
            let mut ash = Device::connect(&s.ctx, "ash", false).await.speaking(version);
            old.received();
            admin.send(ban("ash", "")).await;
            assert_eq!(removals(&mut ash), [("banned by an admin".to_owned(), true)]);
            admin.send(unban("ash")).await;
            let heard = old.received();
            assert!(!heard.iter().any(|m| matches!(m, ServerMsg::BanAdded(_) | ServerMsg::BanLifted { .. })));
            let banned = |m: &ServerMsg| if let ServerMsg::MemberUpdated(m) = m { Some(m.banned) } else { None };
            assert_eq!(heard.iter().filter_map(banned).collect::<Vec<_>>(), [true, false]);
            // What they can still do, by session.
            let ash = Device::connect(&s.ctx, "ash", false).await;
            old.send(ClientMsg::Admin(AdminAction::Ban { session: ash.session(), reason: "spam".into() })).await;
            assert_eq!(s.ctx.db.ban_of("ash").await.unwrap().unwrap().reason, "spam");
        }
    }

    #[tokio::test]
    async fn a_ban_during_sign_in_refuses_them_and_leaves_their_key_unused() {
        let s = server().await;
        s.ctx.config.write().unwrap().min_security_level = 0;
        let key = s.ctx.db.create_privilege_key(crate::db::ADMIN_GROUP).await.unwrap();
        let identity = fireside_identity::Identity::generate("ash").unwrap();
        let uid = identity.uid().to_string();
        // They get past the first check and wait for the lock the ban is made under.
        let guard = s.ctx.role_lock.lock().await;
        let (_conn, _send, mut recv) = crate::owner::tests::knock(&s, &identity, Some(key.clone())).await;
        let soon = std::time::Duration::from_secs(10);
        let known = async {
            while s.ctx.db.member(&uid).await.unwrap().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(soon, known).await.expect("they knocked");
        assert!(s.ctx.db.ban_by(&uid, "spam", None).await.unwrap());
        drop(guard);

        let answer = tokio::time::timeout(soon, fireside_proto::read_frame::<_, ServerMsg>(&mut recv)).await;
        assert_eq!(
            answer.expect("an answer").unwrap(),
            ServerMsg::Rejected(RejectReason::Banned { reason: "spam".into() })
        );
        assert!(s.ctx.hub.sessions_of(&uid).is_empty());
        away(&s.ctx, "misty", &[]).await;
        assert!(s.ctx.db.redeem_privilege_key(&key, "misty").await.unwrap().is_some(), "still good");
    }

    /// Whichever comes first, a banned person is never left connected, and never owns the server
    /// or gets a role from it afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bans_race_promotions_and_ownership_cleanly() {
        let s = server().await;
        let mods = role(&s.ctx, "Mods", Permissions::KICK_MEMBERS).await;
        let mut banner = Device::connect(&s.ctx, "banner", true).await;
        let mut promoter = Device::connect(&s.ctx, "promoter", true).await;
        let mut owner = Device::connect(&s.ctx, "owner", false).await;
        for i in 0..40 {
            s.ctx.db.set_owner(Some("owner")).await.unwrap();
            let uid = format!("ash{i}");
            let _ash = Device::connect(&s.ctx, &uid, false).await;
            let grant = AdminAction::SetMemberRole { uid: uid.clone(), role: mods, granted: true };
            let transfer = AdminAction::TransferOwnership { uid: uid.clone() };
            tokio::join!(
                banner.send(ban(&uid, "")),
                promoter.send(ClientMsg::Admin(grant)),
                owner.send(ClientMsg::Admin(transfer))
            );
            let owns = s.ctx.is_owner(&uid).await.unwrap();
            assert_ne!(banned(&s, &uid).await, owns, "exactly one of the two");
            assert_eq!(s.ctx.hub.sessions_of(&uid).is_empty(), !owns);
        }
    }
}
