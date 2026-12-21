//! One client connection: handshake, then control messages and voice relay.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use bytes::Bytes;
use fireside_identity::PublicIdentity;
use fireside_proto::perms::permission_info;
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, AdminAction, CategoryId, ChannelId, ChannelKind, ClientMsg, EVERYONE_NAME,
    Hierarchy, ImageHash, MAX_CATEGORIES, MAX_CATEGORY_NAME_CHARS, MAX_CHANNEL_NAME_CHARS, MAX_CHANNELS,
    MAX_MEMBERS_LISTED, MAX_MOTD_CHARS, MAX_PINGS, MAX_PRUNE_DAYS, MAX_ROLE_NAME_CHARS, MAX_ROLES,
    MAX_SERVER_NAME_CHARS, MAX_TEXT_LEN, MIN_PROTOCOL_VERSION, MIN_PRUNE_DAYS, Member, PROTOCOL_VERSION, Permissions,
    Presence, RejectReason, Reply, Role, RoleId, ServerMsg, SessionId, UserInfo, UserProfile, VoiceState, clean_color,
    clean_name, clean_nickname, clean_topic, emoji, image, mention, profile, read_frame, voice, write_frame,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::Ctx;
use crate::db::{Pings, Redeemed, Without};
use crate::link::Link;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages waiting on an image upload, per connection. Older ones are dropped.
const MAX_AWAITING: usize = 4;
/// Typing notices are passed on at most this often per connection.
const TYPING_MIN_GAP: Duration = Duration::from_secs(1);
/// Ids of recently posted messages remembered per session (see [`Client::take_sent_texts`]).
const MAX_SENT_TEXTS: usize = 32;

pub async fn handle(incoming: quinn::Incoming, ctx: Arc<Ctx>) -> anyhow::Result<()> {
    let conn = incoming.await.context("QUIC handshake")?;
    let alpn = conn
        .handshake_data()
        .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|data| data.protocol);
    if alpn.as_deref() == Some(fireside_proto::H3_ALPN) {
        return crate::web::transport::handle(conn, ctx).await;
    }

    let (mut send, mut recv) = timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await.context("no control stream")??;
    if alpn.as_deref() == Some(fireside_proto::LEGACY_ALPN) {
        return reject_legacy(&mut send, &mut recv, &conn).await;
    }
    let hello: ClientMsg = timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv)).await.context("no hello")??;
    let mut keying = [0u8; AUTH_EXPORTER_LEN];
    conn.export_keying_material(&mut keying, AUTH_EXPORTER_LABEL, b"")
        .map_err(|_| anyhow::anyhow!("TLS keying material export failed"))?;
    session(Link::quic(conn), send, recv, hello, &keying, ctx).await
}

/// Authenticates a client from its `Hello`, then serves it until it leaves. `keying` is what the
/// `Hello` signature has to cover: TLS exported keying material for native clients, or
/// [`fireside_proto::web_auth_material`] for browsers.
pub async fn session<S, R>(
    link: Link,
    mut send: S,
    mut recv: R,
    hello: ClientMsg,
    keying: &[u8],
    ctx: Arc<Ctx>,
) -> anyhow::Result<()>
where
    S: AsyncWrite + Unpin + Send + 'static,
    R: AsyncRead + Unpin + Send,
{
    let remote = link.remote_address();
    let ClientMsg::Hello { version, public_key, counter, nickname, avatar, signature, privilege_key, profile } = hello
    else {
        bail!("first message wasn't Hello");
    };

    // Everything below either rejects with a reason or ends in Welcome.
    macro_rules! reject {
        ($reason:expr) => {
            return reject(&mut send, &link, $reason).await
        };
    }

    // Newer clients are fine: they hold back what this server lacks (see fireside-proto's docs).
    if version < MIN_PROTOCOL_VERSION {
        reject!(RejectReason::VersionMismatch { server: PROTOCOL_VERSION });
    }
    let Some(nickname) = clean_nickname(&nickname) else {
        reject!(RejectReason::InvalidNickname);
    };
    let Ok(identity) = PublicIdentity::new(&public_key, counter) else {
        reject!(RejectReason::BadSignature);
    };
    if identity.verify_session(keying, &signature).is_err() {
        reject!(RejectReason::BadSignature);
    }
    let level = identity.security_level();
    let min_level = ctx.config().min_security_level;
    if level < min_level {
        reject!(RejectReason::SecurityLevelTooLow { required: min_level, have: level });
    }

    let uid = identity.uid().to_string();
    let connected = ctx.db.upsert_user(&uid, &public_key, &nickname, level).await?;
    if let Some(reason) = connected.ban {
        reject!(RejectReason::Banned { reason });
    }
    let first_seen = connected.first_seen;
    // Held until the session is registered, so a role change can't land between a key granting a
    // role, reading their roles, and the hub knowing about them.
    let role_guard = ctx.role_lock.lock().await;
    if let Some(token) = privilege_key.filter(|t| !t.trim().is_empty()) {
        let redeemed = ctx.db.redeem_privilege_key(&token, &uid).await?;
        match &redeemed {
            Some(Redeemed { group, role: Some(role) }) => {
                tracing::info!(%uid, "redeemed privilege key for group '{group}': granted role '{}'", role.name)
            }
            Some(Redeemed { group, role: None }) => {
                tracing::warn!(%uid, "redeemed privilege key for group '{group}', but no role matches it; nothing granted")
            }
            None => tracing::info!(%uid, "privilege key was invalid or already used"),
        }
        // A newcomer's row says "invite" until a key redeemed on this, their first, connection.
        if let (Some(Redeemed { group, .. }), true) = (&redeemed, connected.is_new) {
            ctx.db.record_join_key(&uid, &token, group).await?;
        }
    }
    // A bad profile shouldn't lock anyone out: connect with an empty one and say why.
    let (profile, profile_error) = match profile::clean_profile(&profile) {
        Ok(profile) => (profile, None),
        Err(why) => (UserProfile::default(), Some(format!("your profile wasn't accepted: {why}"))),
    };
    // Stored before registering, so a failed write can't leave a member nobody removes.
    ctx.db.set_profile(&uid, &profile).await?;
    let roles = ctx.db.member_roles(&uid).await?;
    // A privilege key may just have granted a role: the identity's other sessions get it too,
    // whether or not this one gets in.
    ctx.hub.update_identity(&uid, |u| u.roles.clone_from(&roles));

    // An avatar the server hasn't seen is uploaded after the welcome; until then, none.
    let avatar_known = match &avatar {
        Some(hash) => ctx.db.has_image(hash).await?,
        None => true,
    };
    let presence = ctx.db.presence(&uid).await?;
    let session = ctx.hub.next_session_id();
    let me = UserInfo {
        session,
        uid: uid.clone(),
        nickname: nickname.clone(),
        avatar: avatar.filter(|_| avatar_known),
        roles: roles.clone(),
        first_seen,
        voice_channel: None,
        voice: VoiceState::default(),
        security_level: level,
        profile: profile.clone(),
        public_key,
        presence,
        idle: false,
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMsg>();
    // Config guards are taken into locals so none is held across an await.
    let max_clients = ctx.config().max_clients;
    let server = ctx.config().server_info();
    let (channels, categories) = (ctx.db.channels().await?, ctx.db.categories().await?);
    let snapshot = (channels.clone(), categories.clone());
    let all_roles = ctx.roles().to_vec();
    // Other devices of the same identity stay connected: each connection is its own session.
    // The welcome is queued under the registration lock, so it's this session's first message.
    let welcome = |users: &[UserInfo]| {
        let users = users.to_vec();
        Some(ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
            session,
            server,
            roles: all_roles,
            channels,
            users,
            categories,
        })
    };
    if ctx.hub.register_with(me, tx.clone(), Some(link.clone()), max_clients, welcome).is_err() {
        drop(role_guard);
        reject!(RejectReason::ServerFull);
    }
    drop(role_guard);
    // A ban that landed after the check above swept the sessions before this one registered.
    // Nothing has been written yet, so it's refused like any banned connection.
    let banned = ctx.db.ban_reason(&uid).await;
    if !matches!(banned, Ok(None)) {
        ctx.hub.remove(session);
        if let Some(reason) = banned? {
            reject!(RejectReason::Banned { reason });
        }
    }
    // A channel change between reading the snapshot and registering reached neither the welcome
    // nor this session's broadcasts, so it's sent now. Later changes arrive by broadcast.
    let (channels, categories) = (ctx.db.channels().await?, ctx.db.categories().await?);
    if (&channels, &categories) != (&snapshot.0, &snapshot.1) {
        let _ = tx.send(ServerMsg::CategoriesUpdated(categories));
        let _ = tx.send(ServerMsg::ChannelsUpdated(channels));
    }
    if let Some(gifs) = ctx.config().gifs.offer() {
        let _ = tx.send(ServerMsg::GifSearch(gifs));
    }
    if let Some(message) = profile_error {
        let _ = tx.send(ServerMsg::Error { message });
    }
    let _ = tx.send(ServerMsg::VideoLimits(ctx.video_limits()));
    let _ = tx.send(ServerMsg::VideoStreams(ctx.video.list()));
    crate::dm::deliver_pending(&ctx, &uid, &tx).await?;
    let _ = tx.send(ServerMsg::ScheduledTexts(ctx.db.scheduled_for(&uid).await?));
    // The newest connection's nickname and profile are the identity's now, as they are in the
    // database: bring its other sessions up to date. An avatar still waiting for its upload
    // follows once it arrives.
    ctx.hub.update_identity(&uid, |u| {
        u.nickname.clone_from(&nickname);
        u.profile.clone_from(&profile);
        if avatar_known {
            u.avatar = avatar;
        }
    });
    ctx.db.set_avatar(&uid, &nickname, avatar.as_ref().filter(|_| avatar_known)).await?;
    let via = if link.is_web() { "browser" } else { "app" };
    tracing::info!(%remote, %uid, session, "{nickname} connected from the {via} (security level {level}, protocol v{version})");

    // Writer: drains the outbound queue into the control stream.
    let writer = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            while let Some(mut msg) = rx.recv().await {
                if version < emoji::TOKENS_SINCE {
                    untag_emoji(&mut msg, &ctx);
                }
                if write_frame(&mut send, &msg).await.is_err() {
                    break;
                }
            }
        }
    });
    // Voice: forward each datagram to the sender's voice channel.
    let voice_task = tokio::spawn({
        let (link, ctx) = (link.clone(), ctx.clone());
        async move {
            while let Some(packet) = link.read_datagram().await {
                if voice::decode_outgoing(&packet).is_none() || packet.len() > 2 + voice::MAX_OPUS_PAYLOAD {
                    continue;
                }
                let peers = ctx.hub.voice_peers(session, &ctx.roles());
                if peers.is_empty() {
                    continue;
                }
                let relayed = Bytes::from(voice::relay(session, &packet));
                for peer in peers {
                    peer.send_datagram(relayed.clone());
                }
            }
        }
    });

    // Screen share frames: one unidirectional stream each. Browsers can't share or watch yet.
    let video_task = link.native().map(|conn| tokio::spawn(crate::video::receive(conn.clone(), session, ctx.clone())));

    let mut client = Client::new(session, uid.clone(), tx.clone(), ctx.clone());
    client.public_key = public_key;
    if let (Some(hash), false) = (avatar, avatar_known) {
        let msg = ClientMsg::SetProfile { nickname: nickname.clone(), avatar: Some(hash), profile };
        client.await_image(hash, msg);
    }
    let result = client.run(&mut recv).await;

    voice_task.abort();
    if let Some(video_task) = video_task {
        video_task.abort();
    }
    ctx.video.moved(&ctx.hub, session, None);
    drop(client);
    drop(tx);
    // Tells whoever could see it.
    ctx.hub.remove(session);
    writer.abort();
    // So the member list's last_seen is when they left. Best effort: the session is over anyway.
    if let Err(e) = ctx.db.touch_user(&uid).await {
        tracing::warn!(%uid, "couldn't record last seen: {e:#}");
    }
    tracing::info!(%uid, session, "{nickname} disconnected");
    result
}

/// A connected, authenticated client. The IRC gateway drives one too, so both front ends share
/// the same checks, storage and broadcasts.
pub(crate) struct Client {
    session: SessionId,
    uid: String,
    tx: mpsc::UnboundedSender<ServerMsg>,
    ctx: Arc<Ctx>,
    /// Messages parked until the client uploads the image they refer to.
    awaiting: VecDeque<(ImageHash, ClientMsg)>,
    public_key: [u8; 32],
    dm_limiter: crate::dm::Limiter,
    /// When the last typing notice was passed on.
    last_typing: Option<std::time::Instant>,
    /// Ids of text messages this session posted or edited, for the IRC gateway to tell its own
    /// echoes from the same identity's messages sent from another device. Drained with
    /// [`Client::take_sent_texts`].
    sent_texts: Vec<i64>,
}

impl Client {
    pub(crate) fn new(session: SessionId, uid: String, tx: mpsc::UnboundedSender<ServerMsg>, ctx: Arc<Ctx>) -> Self {
        // The handshake sets `public_key`; IRC sessions can't send DMs, so never need it.
        Self {
            session,
            uid,
            tx,
            ctx,
            awaiting: VecDeque::new(),
            public_key: [0; 32],
            dm_limiter: Default::default(),
            last_typing: None,
            sent_texts: Vec::new(),
        }
    }

    /// Ids of the text messages posted or edited since the last call.
    pub(crate) fn take_sent_texts(&mut self) -> Vec<i64> {
        std::mem::take(&mut self.sent_texts)
    }

    fn sent_text(&mut self, id: i64) {
        // Only the IRC gateway drains these; keep the app's from piling up.
        if self.sent_texts.len() >= MAX_SENT_TEXTS {
            self.sent_texts.remove(0);
        }
        self.sent_texts.push(id);
    }

    async fn run(&mut self, recv: &mut (impl AsyncRead + Unpin)) -> anyhow::Result<()> {
        loop {
            let msg: ClientMsg = match read_frame(recv).await {
                Ok(msg) => msg,
                Err(fireside_proto::FrameError::Closed) => return Ok(()),
                // Most likely a request from a newer client. Say so rather than leave it waiting.
                Err(fireside_proto::FrameError::Unknown(why)) => {
                    tracing::debug!(session = self.session, "skipped an unknown message: {why}");
                    self.send(ServerMsg::Error {
                        message: "this server doesn't understand that yet (it may be older than your client)".into(),
                    });
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            // An upload can release parked messages, which are handled in order after it.
            let mut queue = VecDeque::from([msg]);
            while let Some(msg) = queue.pop_front() {
                self.handle(msg, &mut queue).await?;
            }
        }
    }

    fn send(&self, msg: ServerMsg) {
        let _ = self.tx.send(msg);
    }

    fn error(&self, message: impl Into<String>) {
        self.send(ServerMsg::Error { message: message.into() });
    }

    fn me(&self) -> Option<UserInfo> {
        self.ctx.hub.user(self.session)
    }

    fn update_me(&self, change: impl FnOnce(&mut UserInfo)) {
        if let Some(info) = self.ctx.hub.update(self.session, change) {
            self.ctx.video.moved(&self.ctx.hub, self.session, info.voice_channel);
        }
    }

    /// Changes what belongs to the identity (nickname, avatar, profile) on every one of its
    /// sessions, so its other devices and everyone watching them see it too.
    fn update_identity(&self, change: impl Fn(&mut UserInfo)) {
        self.ctx.hub.update_identity(&self.uid, change);
    }

    /// Sets this identity's status to what `choose` makes of the stored one, on every device
    /// (going invisible reads as leaving to everyone else), and returns the one before. One
    /// change at a time, under `role_lock` (which registration holds while reading the status),
    /// so the database and the hub agree on which came last.
    pub(crate) async fn set_presence_with(
        &self,
        choose: impl FnOnce(Presence) -> Presence,
    ) -> anyhow::Result<Presence> {
        let _guard = self.ctx.role_lock.lock().await;
        let current = self.ctx.db.presence(&self.uid).await?;
        let wanted = choose(current);
        if wanted != current {
            self.ctx.db.set_presence(&self.uid, wanted).await?;
            self.update_identity(|u| u.presence = wanted);
        }
        Ok(current)
    }

    /// Joins a voice channel, taking this identity's other devices out of voice first. The hub
    /// tells everyone, in order.
    fn join_voice(&self, channel: ChannelId) {
        let ctx = &self.ctx;
        // Checked again under the hub lock, with the roles as they are then: a role change reloads
        // them before evicting under the same lock, so one of the two always sees the other.
        let change = ctx
            .hub
            .join_voice_if(self.session, channel, |u| u.permissions(&ctx.roles()).has(Permissions::CONNECT_VOICE));
        for (info, _) in change.moved {
            ctx.video.moved(&ctx.hub, info.session, None);
        }
        if change.joined.is_some() {
            ctx.video.moved(&ctx.hub, self.session, Some(channel));
        }
    }

    /// Parks `msg` until the client uploads `hash`, and asks for it.
    fn await_image(&mut self, hash: ImageHash, msg: ClientMsg) {
        if self.awaiting.len() >= MAX_AWAITING {
            self.awaiting.pop_front();
        }
        self.awaiting.push_back((hash, msg));
        self.send(ServerMsg::NeedImage { hash });
    }

    /// True if the image is stored (or there's no image). Otherwise parks `msg` and returns false.
    async fn have_image(&mut self, hash: Option<ImageHash>, msg: &ClientMsg) -> anyhow::Result<bool> {
        match hash {
            Some(hash) if !self.ctx.db.has_image(&hash).await? => {
                self.await_image(hash, msg.clone());
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    pub(crate) async fn handle(&mut self, msg: ClientMsg, queue: &mut VecDeque<ClientMsg>) -> anyhow::Result<()> {
        let ctx = self.ctx.clone();
        match msg {
            ClientMsg::Hello { .. } | ClientMsg::Challenge => self.error("already authenticated"),
            ClientMsg::JoinVoice { channel } => {
                if !self.require(Permissions::CONNECT_VOICE) {
                    return Ok(());
                }
                if ctx.db.channel_kind(channel).await? != Some(ChannelKind::Voice) {
                    self.error("not a voice channel");
                } else {
                    self.join_voice(channel);
                }
            }
            ClientMsg::LeaveVoice => self.update_me(|u| u.voice_channel = None),
            ClientMsg::SendText { channel, body, pings, role_pings, reply_to } => {
                if !self.require(Permissions::SEND_MESSAGES) {
                    return Ok(());
                }
                let body = body.trim();
                if body.is_empty() || body.len() > MAX_TEXT_LEN {
                    self.error("message is empty or too long");
                } else if !self.text_allowed(channel).await? {
                    // Refused with the wait; nothing stored.
                } else if ctx.db.channel_kind(channel).await? != Some(ChannelKind::Text) {
                    self.error("not a text channel");
                } else if let Some(me) = self.me() {
                    let roles = ctx.roles();
                    let everyone = me.permissions(&roles).has(Permissions::MENTION_EVERYONE);
                    // A reply to a message that's gone (or was never here) is sent as a plain one.
                    let reply = match reply_to {
                        Some(to) => ctx.db.original(channel, to).await?.map(|o| Reply { to, original: Some(o) }),
                        None => None,
                    };
                    // A reply may ping the person it answers without naming them.
                    let answered = reply
                        .as_ref()
                        .and_then(|r| r.original.as_ref())
                        .map(|o| o.author_uid.clone())
                        .filter(|uid| *uid != self.uid && pings.contains(uid));
                    let mut people = checked_pings(&ctx, body, pings).await?;
                    if let Some(uid) = answered
                        && !people.contains(&uid)
                        && people.len() < MAX_PINGS
                    {
                        people.push(uid);
                    }
                    let pings = Pings {
                        people,
                        // Without the permission `@everyone` stays plain text, as on Discord.
                        mass: mention::mass(body).filter(|_| everyone),
                        roles: checked_role_pings(body, role_pings, &roles, everyone),
                    };
                    // The server's emoji go in by id, so renaming one doesn't lose it from here.
                    let body = emoji::tag(body, &ctx.config().custom_emoji());
                    let message = ctx.db.insert_message(channel, &self.uid, &me.nickname, &body, pings, reply).await?;
                    self.sent_text(message.id);
                    ctx.hub.broadcast(&ServerMsg::Text(message), None);
                }
            }
            ClientMsg::FetchHistory { channel } => {
                let messages = ctx.db.history(channel).await?;
                self.send(ServerMsg::History { channel, messages });
            }
            ClientMsg::FetchHistoryBefore { channel, before } => {
                let messages = ctx.db.history_page(channel, before).await?;
                let start = (messages.len() as i64) < crate::db::HISTORY_LIMIT;
                self.send(ServerMsg::HistoryBefore { channel, before, messages, start });
            }
            ClientMsg::SetProfile { ref nickname, avatar, ref profile } => {
                let Some(nickname) = clean_nickname(nickname) else {
                    self.error("nickname is empty or too long");
                    return Ok(());
                };
                let profile = match profile::clean_profile(profile) {
                    Ok(profile) => profile,
                    Err(why) => {
                        self.error(format!("profile not saved: {why}"));
                        return Ok(());
                    }
                };
                if self.have_image(avatar, &msg).await? {
                    ctx.db.set_avatar(&self.uid, &nickname, avatar.as_ref()).await?;
                    ctx.db.set_profile(&self.uid, &profile).await?;
                    self.update_identity(|u| {
                        u.nickname.clone_from(&nickname);
                        u.avatar = avatar;
                        u.profile.clone_from(&profile);
                    });
                }
            }
            ClientMsg::UploadImage { bytes } => {
                let hash = match image::validate(&bytes) {
                    Ok(hash) => hash,
                    Err(why) => {
                        // Forget whatever was waiting on it, or it would sit there forever.
                        self.awaiting.clear();
                        self.error(why);
                        return Ok(());
                    }
                };
                if !self.awaiting.iter().any(|(h, _)| *h == hash) {
                    return Ok(()); // Nobody asked for it.
                }
                ctx.db.put_image(&hash, &bytes).await?;
                let (ready, rest): (Vec<_>, Vec<_>) = self.awaiting.drain(..).partition(|(h, _)| *h == hash);
                self.awaiting = rest.into();
                queue.extend(ready.into_iter().map(|(_, m)| m));
            }
            ClientMsg::FetchImage { hash } => match ctx.db.image(&hash).await? {
                Some(bytes) => self.send(ServerMsg::Image { hash, bytes }),
                None => self.send(ServerMsg::ImageUnavailable { hash }),
            },
            ClientMsg::SetVoiceState { self_mute, self_deaf } => self.update_me(|u| {
                u.voice.self_deaf = self_deaf;
                // Deafening also mutes, like every other voice app.
                u.voice.self_mute = self_mute || self_deaf;
            }),
            ClientMsg::FetchUser { uid } => {
                // UIDs are short; anything long isn't one, so don't bother the database.
                let known = if uid.len() <= 64 { ctx.db.known_user(&uid).await? } else { None };
                self.send(match known {
                    Some(user) => ServerMsg::KnownUser(user),
                    None => ServerMsg::UserUnknown { uid },
                });
            }
            ClientMsg::StartVideo { stream, request } => {
                let limits = ctx.video_limits();
                if let Err(e) = ctx.video.start(&ctx.hub, (self.session, stream), request, &limits) {
                    self.send(ServerMsg::VideoStopped { stream, reason: e.to_string() });
                }
            }
            ClientMsg::StopVideo { stream } => ctx.video.stop(&ctx.hub, (self.session, stream), None),
            ClientMsg::WatchVideo { session, stream } => {
                if let Err(e) = ctx.video.watch(&ctx, self.session, (session, stream)) {
                    self.error(e.to_string());
                }
            }
            ClientMsg::UnwatchVideo { session, stream } => ctx.video.unwatch(&ctx.hub, self.session, (session, stream)),
            ClientMsg::RequestKeyframe { session, stream } => {
                ctx.video.viewer_wants_keyframe(&ctx.hub, self.session, (session, stream))
            }
            ClientMsg::Admin(ref action) => self.admin(action.clone(), &msg).await?,
            ClientMsg::FetchMembers => {
                if !self.require(Permissions::ASSIGN_ROLES) {
                    return Ok(());
                }
                let mut members: Vec<Member> = ctx.db.members(MAX_MEMBERS_LISTED).await?;
                // Online members count as seen now, so they lead the list even if they connected
                // long ago (and one that fell past the limit is brought back).
                let now = crate::db::now();
                // Not someone invisible: they look offline here too.
                for user in ctx.hub.users_visible_to(&self.uid) {
                    match members.iter_mut().find(|m| m.uid == user.uid) {
                        Some(m) => m.last_seen = now,
                        None => {
                            if let Some(mut m) = ctx.db.member(&user.uid).await?.filter(|m| !m.banned) {
                                m.last_seen = now;
                                members.push(m);
                            }
                        }
                    }
                }
                members.sort_by(|a, b| b.last_seen.cmp(&a.last_seen).then_with(|| a.uid.cmp(&b.uid)));
                members.truncate(MAX_MEMBERS_LISTED);
                self.send(ServerMsg::Members(members));
            }
            ClientMsg::DeleteMessage { channel, message } => {
                let Some(author) = ctx.db.message_author(channel, message).await? else {
                    self.error("no such message");
                    return Ok(());
                };
                if author != self.uid && !self.require(Permissions::DELETE_MESSAGES) {
                    return Ok(());
                }
                if ctx.db.delete_message(channel, message).await? {
                    if author != self.uid {
                        tracing::info!(uid = %self.uid, channel, message, "deleted a message by {author}");
                    }
                    ctx.hub.broadcast(&ServerMsg::MessageDeleted { channel, message }, None);
                }
            }
            ClientMsg::ScheduleText { channel, body, pings, role_pings, send_at } => {
                use fireside_proto::scheduled::{MAX_SCHEDULED, check_time};
                if !self.require(Permissions::SEND_MESSAGES) {
                    return Ok(());
                }
                let body = body.trim();
                let send_at = check_time(send_at, crate::db::now());
                let refusal = if body.is_empty() || body.len() > MAX_TEXT_LEN {
                    Some("message is empty or too long".to_owned())
                } else if ctx.db.channel_kind(channel).await? != Some(ChannelKind::Text) {
                    Some("not a text channel".to_owned())
                } else if let Err(why) = send_at {
                    Some(why.to_owned())
                } else if ctx.db.scheduled_count(&self.uid).await? >= MAX_SCHEDULED as i64 {
                    Some(format!("you can have at most {MAX_SCHEDULED} scheduled messages here"))
                } else {
                    None
                };
                let (None, Ok(send_at)) = (refusal.as_ref(), send_at) else {
                    self.error(refusal.unwrap_or_default());
                    return Ok(());
                };
                // Pings are checked when it's posted, against who's named then.
                let pings: Vec<String> = pings.into_iter().filter(|p| p.len() <= 64).take(MAX_PINGS).collect();
                let role_pings: Vec<RoleId> = role_pings.into_iter().take(MAX_PINGS).collect();
                ctx.db.add_scheduled(&self.uid, channel, body, &pings, &role_pings, send_at).await?;
                ctx.scheduler.notify_one();
                crate::scheduled::push_list(&ctx, &self.uid).await?;
            }
            ClientMsg::CancelScheduled { id } => {
                if ctx.db.cancel_scheduled(&self.uid, id).await? {
                    crate::scheduled::push_list(&ctx, &self.uid).await?;
                } else {
                    self.error("that scheduled message was already sent or cancelled");
                }
            }
            ClientMsg::EditMessage { channel, message, body, pings, role_pings } => {
                if !self.require(Permissions::SEND_MESSAGES) {
                    return Ok(());
                }
                let body = body.trim();
                if body.is_empty() || body.len() > MAX_TEXT_LEN {
                    self.error("message is empty or too long");
                    return Ok(());
                }
                let Some(current) = ctx.db.message(channel, message).await? else {
                    self.error("no such message");
                    return Ok(());
                };
                if current.author_uid != self.uid {
                    self.error("you can only edit your own messages");
                    return Ok(());
                }
                // The server's emoji go in by id, as when it was sent. The same text is no change,
                // even with an emoji named as it's called now rather than as it was then.
                let list = ctx.config().custom_emoji();
                let tagged = emoji::tag(body, &list);
                if emoji::untag(&current.body, &list) == emoji::untag(&tagged, &list) {
                    return Ok(());
                }
                // Not TextTooSoon: clients take that as the answer to a message they sent.
                if let Err(wait) = ctx.slow_mode.flood(&self.uid, std::time::Instant::now()) {
                    self.error(format!("you're sending too fast; try again in {}s", wait.div_ceil(1000)));
                    return Ok(());
                }
                let mut pings = self.checked(body, pings, role_pings).await?;
                // A reply pings the person it answers without naming them; an edit keeps that.
                let answered = current.reply.as_ref().and_then(|r| r.original.as_ref()).map(|o| &o.author_uid);
                if let Some(uid) = answered
                    && current.pings.contains(uid)
                    && !pings.people.contains(uid)
                    && pings.people.len() < MAX_PINGS
                {
                    pings.people.push(uid.clone());
                }
                if let Some(edited) = ctx.db.edit_message(channel, message, &self.uid, &tagged, pings).await? {
                    self.sent_text(edited.id);
                    ctx.hub.broadcast(&ServerMsg::MessageEdited(edited), None);
                }
            }
            ClientMsg::SendDm { to, sealed } => {
                let sender = (self.uid.as_str(), self.public_key);
                crate::dm::send(&ctx, &mut self.dm_limiter, sender, &self.tx, to, sealed).await?;
            }
            ClientMsg::AckDms { ids } => {
                ctx.db.ack_dms(&self.uid, &ids).await?;
            }
            ClientMsg::Typing { channel } => {
                let now = std::time::Instant::now();
                if self.last_typing.is_some_and(|at| now.duration_since(at) < TYPING_MIN_GAP) {
                    return Ok(());
                }
                if ctx.db.channel_kind(channel).await? == Some(ChannelKind::Text) {
                    self.last_typing = Some(now);
                    // Not to those who can't see us: an invisible session stays out of sight.
                    ctx.hub.broadcast_about(self.session, &ServerMsg::Typing { channel, session: self.session });
                }
            }
            ClientMsg::SetPresence { presence } => {
                self.set_presence_with(|_| presence).await?;
            }
            ClientMsg::SetIdle { idle } => ctx.hub.set_idle(self.session, idle),
        }
        Ok(())
    }

    /// Runs an admin action after checking the permission and rank it needs (see
    /// [`AdminAction`]).
    async fn admin(&mut self, action: AdminAction, msg: &ClientMsg) -> anyhow::Result<()> {
        let ctx = self.ctx.clone();
        tracing::info!(uid = %self.uid, "admin action: {action:?}");
        // Role changes run one at a time, so each one's checks see the roles it changes.
        let role_change = matches!(
            action,
            AdminAction::CreateRole { .. }
                | AdminAction::UpdateRole { .. }
                | AdminAction::DeleteRole { .. }
                | AdminAction::MoveRole { .. }
                | AdminAction::SetMemberRole { .. }
                // Bans run the last-administrator check, so they serialise with role changes.
                | AdminAction::Ban { .. }
                // So is a prune, which also reads members' roles.
                | AdminAction::PruneMembers { .. }
        );
        let _guard = if role_change { Some(ctx.role_lock.lock().await) } else { None };
        let roles = ctx.roles();
        let Some(rank) = self.me().map(|u| u.hierarchy(&roles)) else { return Ok(()) };
        // Bails out of the action (the client has been told why) unless the check passed.
        macro_rules! check {
            ($ok:expr) => {
                if !$ok {
                    return Ok(());
                }
            };
        }
        match action {
            AdminAction::UpdateServer { name, motd, icon, min_security_level } => {
                check!(self.need(&rank, Permissions::EDIT_SERVER));
                let Some(name) = clean_name(&name, MAX_SERVER_NAME_CHARS) else {
                    self.error("server name is empty or too long");
                    return Ok(());
                };
                let motd = motd.trim().to_owned();
                if motd.chars().count() > MAX_MOTD_CHARS {
                    self.error("message of the day is too long");
                    return Ok(());
                }
                if !self.have_image(icon, msg).await? {
                    return Ok(());
                }
                let info = ctx.update_config(|c| {
                    c.name = name;
                    c.motd = motd;
                    c.icon = icon.as_ref().map(image::to_hex);
                    c.min_security_level = min_security_level.min(64);
                })?;
                ctx.hub.broadcast(&ServerMsg::ServerUpdated(info), None);
            }
            AdminAction::CreateChannel { name, kind, category } => {
                check!(self.need(&rank, Permissions::CREATE_CHANNELS));
                let Some(name) = clean_name(&name, MAX_CHANNEL_NAME_CHARS) else {
                    self.error("channel name is empty or too long");
                    return Ok(());
                };
                if ctx.db.channels().await?.len() >= MAX_CHANNELS {
                    self.error("this server has the most channels it can have");
                    return Ok(());
                }
                if !self.category_ok(category).await? {
                    return Ok(());
                }
                ctx.db.create_channel(&name, kind, category).await?;
                self.broadcast_channels().await?;
            }
            AdminAction::UpdateChannel { channel, name, voice, topic, slow_mode_secs } => {
                let Some(current) = ctx.db.channel(channel).await? else {
                    self.error("no such channel");
                    return Ok(());
                };
                let Some(name) = clean_name(&name, MAX_CHANNEL_NAME_CHARS) else {
                    self.error("channel name is empty or too long");
                    return Ok(());
                };
                let Some(topic) = clean_topic(&topic) else {
                    self.error("the topic is too long or has more than one line");
                    return Ok(());
                };
                let edits = name != current.name
                    || voice.clamped() != current.voice
                    || (current.kind == ChannelKind::Text && slow_mode_secs != current.slow_mode_secs);
                let retopics = topic != current.topic;
                check!(!edits || self.need(&rank, Permissions::EDIT_CHANNELS));
                check!(!retopics || self.need(&rank, Permissions::SET_TOPICS));
                if !edits && !retopics {
                    return Ok(());
                }
                if ctx.db.update_channel(channel, &name, voice, &topic, slow_mode_secs).await? {
                    self.broadcast_channels().await?;
                } else {
                    self.error("no such channel");
                }
            }
            AdminAction::DeleteChannel { channel } => {
                check!(self.need(&rank, Permissions::DELETE_CHANNELS));
                let channels = ctx.db.channels().await?;
                let Some(target) = channels.iter().find(|c| c.id == channel) else {
                    self.error("no such channel");
                    return Ok(());
                };
                if target.kind == ChannelKind::Text
                    && channels.iter().filter(|c| c.kind == ChannelKind::Text).count() == 1
                {
                    self.error("a server needs at least one text channel");
                    return Ok(());
                }
                ctx.db.delete_channel(channel).await?;
                for info in ctx.hub.evict_channel(channel) {
                    ctx.video.moved(&ctx.hub, info.session, None);
                }
                self.broadcast_channels().await?;
            }
            // Server mute and deafen are the person's, so another device doesn't get around them.
            AdminAction::SetUserVoice { session, server_mute, server_deaf } => {
                let Some(target) = ctx.hub.user(session) else {
                    self.error("that user has left");
                    return Ok(());
                };
                let mutes = target.voice.server_mute != server_mute;
                let deafens = target.voice.server_deaf != server_deaf;
                if !mutes && !deafens {
                    return Ok(());
                }
                check!(!mutes || self.need(&rank, Permissions::MUTE_MEMBERS));
                check!(!deafens || self.need(&rank, Permissions::DEAFEN_MEMBERS));
                check!(self.outranks_member(&rank, &target.nickname, &target.hierarchy(&roles)));
                ctx.hub.update_identity(&target.uid, |u| {
                    u.voice.server_mute = server_mute;
                    u.voice.server_deaf = server_deaf;
                });
            }
            AdminAction::Kick { session, reason } => self.remove_user(&rank, &roles, session, reason, false).await?,
            AdminAction::Ban { session, reason } => self.remove_user(&rank, &roles, session, reason, true).await?,
            AdminAction::CreateCategory { name } => {
                check!(self.need(&rank, Permissions::MANAGE_CATEGORIES));
                let Some(name) = clean_name(&name, MAX_CATEGORY_NAME_CHARS) else {
                    self.error("category name is empty or too long");
                    return Ok(());
                };
                if ctx.db.categories().await?.len() >= MAX_CATEGORIES {
                    self.error("this server has the most categories it can have");
                    return Ok(());
                }
                ctx.db.create_category(&name).await?;
                self.broadcast_categories().await?;
            }
            AdminAction::RenameCategory { category, name } => {
                check!(self.need(&rank, Permissions::MANAGE_CATEGORIES));
                let Some(name) = clean_name(&name, MAX_CATEGORY_NAME_CHARS) else {
                    self.error("category name is empty or too long");
                    return Ok(());
                };
                if ctx.db.rename_category(category, &name).await? {
                    self.broadcast_categories().await?;
                } else {
                    self.error("no such category");
                }
            }
            AdminAction::DeleteCategory { category } => {
                check!(self.need(&rank, Permissions::MANAGE_CATEGORIES));
                if ctx.db.delete_category(category).await? {
                    self.broadcast_categories().await?;
                    self.broadcast_channels().await?;
                } else {
                    self.error("no such category");
                }
            }
            AdminAction::MoveChannel { channel, category, index } => {
                check!(self.need(&rank, Permissions::ARRANGE_CHANNELS));
                if !self.category_ok(category).await? {
                    return Ok(());
                }
                if ctx.db.move_channel(channel, category, index as usize).await? {
                    self.broadcast_channels().await?;
                } else {
                    self.error("no such channel");
                }
            }
            AdminAction::MoveCategory { category, index } => {
                check!(self.need(&rank, Permissions::ARRANGE_CHANNELS));
                if ctx.db.move_category(category, index as usize).await? {
                    self.broadcast_categories().await?;
                } else {
                    self.error("no such category");
                }
            }
            AdminAction::DisconnectVoice { session } => {
                check!(self.need(&rank, Permissions::DISCONNECT_MEMBERS));
                let Some(target) = ctx.hub.user(session) else {
                    self.error("that user has left");
                    return Ok(());
                };
                check!(self.outranks_member(&rank, &target.nickname, &target.hierarchy(&roles)));
                // Whichever of their devices is in voice.
                for info in ctx.hub.update_identity(&target.uid, |u| u.voice_channel = None) {
                    ctx.video.moved(&ctx.hub, info.session, None);
                }
            }
            AdminAction::AddEmoji { name, image: hash } => {
                check!(self.need(&rank, Permissions::MANAGE_EMOJI));
                let Some(name) = emoji::clean_name(&name) else {
                    self.error("emoji names are 2 to 32 letters, digits or underscores");
                    return Ok(());
                };
                let replacing = ctx.config().emoji.contains_key(&name);
                if !replacing && ctx.config().emoji.len() >= emoji::MAX_EMOJI {
                    self.error("this server has the most emoji it can have");
                    return Ok(());
                }
                if !self.have_image(Some(hash), msg).await? {
                    return Ok(());
                }
                if ctx.db.image(&hash).await?.is_none_or(|bytes| bytes.len() > emoji::MAX_EMOJI_BYTES) {
                    self.error("emoji images can be at most 256 KB");
                    return Ok(());
                }
                // Checked again under the config lock: another admin may have filled it meanwhile.
                let mut full = false;
                let info = ctx.update_config(|c| {
                    full = !c.emoji.contains_key(&name) && c.emoji.len() >= emoji::MAX_EMOJI;
                    if full {
                        return;
                    }
                    // A new image for one that's there keeps its id, so its messages show it.
                    let id = match c.emoji.get(&name) {
                        Some(e) => e.id,
                        None => c.new_emoji_id(),
                    };
                    c.emoji.insert(name, crate::config::Emoji { id, image: image::to_hex(&hash) });
                })?;
                if full {
                    self.error("this server has the most emoji it can have");
                } else {
                    ctx.hub.broadcast(&ServerMsg::ServerUpdated(info), None);
                }
            }
            AdminAction::RenameEmoji { from, to } => {
                check!(self.need(&rank, Permissions::MANAGE_EMOJI));
                let Some(to) = emoji::clean_name(&to) else {
                    self.error("emoji names are 2 to 32 letters, digits or underscores");
                    return Ok(());
                };
                let from = from.trim().to_ascii_lowercase();
                let mut problem = None;
                let info = ctx.update_config(|c| {
                    if c.emoji.contains_key(&to) {
                        problem = Some("there's already an emoji with that name");
                    } else if let Some(hash) = c.emoji.remove(&from) {
                        c.emoji.insert(to, hash);
                    } else {
                        problem = Some("no such emoji");
                    }
                })?;
                match problem {
                    Some(why) => self.error(why),
                    None => ctx.hub.broadcast(&ServerMsg::ServerUpdated(info), None),
                }
            }
            AdminAction::DeleteEmoji { name } => {
                check!(self.need(&rank, Permissions::MANAGE_EMOJI));
                let name = name.trim().to_ascii_lowercase();
                if ctx.config().emoji.contains_key(&name) {
                    let info = ctx.update_config(|c| {
                        c.emoji.remove(&name);
                    })?;
                    ctx.hub.broadcast(&ServerMsg::ServerUpdated(info), None);
                }
            }
            AdminAction::CreateRole { name, color, permissions, hoist, mentionable } => {
                check!(self.need(&rank, Permissions::MANAGE_ROLES));
                let Some(name) = clean_name(&name, MAX_ROLE_NAME_CHARS) else {
                    self.error("role name is empty or too long");
                    return Ok(());
                };
                let Some(color) = clean_color(color) else {
                    self.error("that isn't a valid colour");
                    return Ok(());
                };
                if roles.len() >= MAX_ROLES {
                    self.error("this server has the most roles it can have");
                    return Ok(());
                }
                // It goes in at 1, pushing yours up; with only @everyone you couldn't manage it.
                if rank.top < 1 {
                    self.error(format!("you need a role above {EVERYONE_NAME} to create roles"));
                    return Ok(());
                }
                // Bits this version doesn't know mean nothing; don't store them.
                let permissions = Permissions(permissions.0 & Permissions::ALL.0);
                check!(self.may_grant(&rank, permissions));
                let id = ctx.db.create_role(&name, color, permissions, hoist, mentionable).await?;
                tracing::info!(uid = %self.uid, role = id, "created role '{name}'");
                self.roles_changed().await?;
            }
            AdminAction::UpdateRole { role, name, color, permissions, hoist, mentionable } => {
                check!(self.need(&rank, Permissions::MANAGE_ROLES));
                let Some(old) = self.find_role(&roles, role) else { return Ok(()) };
                check!(self.outranks_role(&rank, old));
                // @everyone keeps its name, colour, hoist and mentionable; only its permissions change.
                let (name, color, hoist, mentionable) = if old.is_everyone() {
                    (old.name.clone(), old.color, old.hoist, old.mentionable)
                } else {
                    let Some(name) = clean_name(&name, MAX_ROLE_NAME_CHARS) else {
                        self.error("role name is empty or too long");
                        return Ok(());
                    };
                    let Some(color) = clean_color(color) else {
                        self.error("that isn't a valid colour");
                        return Ok(());
                    };
                    (name, color, hoist, mentionable)
                };
                // Known bits come from the client; unknown ones already on the role stay put.
                let permissions =
                    Permissions((permissions.0 & Permissions::ALL.0) | (old.permissions.0 & !Permissions::ALL.0));
                check!(self.may_grant(&rank, permissions.difference(old.permissions)));
                let loses_admin = old.permissions.contains(Permissions::ADMINISTRATOR)
                    && !permissions.contains(Permissions::ADMINISTRATOR);
                check!(!loses_admin || self.keeps_an_admin(Without { role: Some(role), ..Default::default() }).await?);
                if ctx.db.update_role(role, &name, color, permissions, hoist, mentionable).await? {
                    tracing::info!(uid = %self.uid, role, "updated role '{name}'");
                    let roles = self.roles_changed().await?;
                    self.enforce_connect_voice(&roles);
                }
            }
            AdminAction::DeleteRole { role } => {
                check!(self.need(&rank, Permissions::MANAGE_ROLES));
                let Some(old) = self.find_role(&roles, role) else { return Ok(()) };
                if old.is_everyone() {
                    self.error(format!("the {EVERYONE_NAME} role can't be deleted"));
                    return Ok(());
                }
                check!(self.outranks_role(&rank, old));
                let admin = old.permissions.contains(Permissions::ADMINISTRATOR);
                check!(!admin || self.keeps_an_admin(Without { role: Some(role), ..Default::default() }).await?);
                if ctx.db.delete_role(role).await? {
                    tracing::info!(uid = %self.uid, role, "deleted role '{}'", old.name);
                    // RolesUpdated tells clients to drop it from members too.
                    ctx.hub.strip_role(role);
                    let roles = self.roles_changed().await?;
                    self.enforce_connect_voice(&roles);
                }
            }
            AdminAction::MoveRole { role, position } => {
                check!(self.need(&rank, Permissions::MANAGE_ROLES));
                let Some(old) = self.find_role(&roles, role) else { return Ok(()) };
                if old.is_everyone() {
                    self.error(format!("the {EVERYONE_NAME} role can't be moved"));
                    return Ok(());
                }
                let top = roles.len().saturating_sub(1).max(1) as i32;
                let position = position.clamp(1, top);
                if position == old.position {
                    return Ok(());
                }
                // Strictly below your top role, both where it is and where it goes, with no
                // exception for administrators: otherwise an administrator could lift a role of
                // their own above a fellow administrator's (or drop the shared top role beneath
                // it) and then outrank them.
                if old.position >= rank.top || position >= rank.top {
                    self.error("you can only move roles below your highest role");
                    return Ok(());
                }
                if ctx.db.move_role(role, position).await? {
                    tracing::info!(uid = %self.uid, role, position, "moved role '{}'", old.name);
                    self.roles_changed().await?;
                }
            }
            AdminAction::SetMemberRole { uid, role, granted } => {
                check!(self.need(&rank, Permissions::ASSIGN_ROLES));
                if role == fireside_proto::EVERYONE_ROLE {
                    self.error(format!("everyone has the {EVERYONE_NAME} role"));
                    return Ok(());
                }
                let Some(role_info) = self.find_role(&roles, role) else { return Ok(()) };
                check!(self.outranks_role(&rank, role_info));
                let Some(mut member) = ctx.db.member(&uid).await? else {
                    self.error("nobody with that UID has been here");
                    return Ok(());
                };
                if member.banned {
                    self.error(format!("{} is banned", member.nickname));
                    return Ok(());
                }
                // Online, the hub has their roles; offline, the database does. Both are read under
                // role_lock (held here, and by the handshake until a session is registered).
                let online = ctx.hub.user_by_uid(&uid);
                let held = online.as_ref().map_or(&member.roles, |u| &u.roles).clone();
                // Your own roles below your top one are yours to change.
                if uid != self.uid {
                    let name = online.as_ref().map_or(&member.nickname, |u| &u.nickname).clone();
                    check!(self.outranks_member(&rank, &name, &Hierarchy::of(&roles, &held)));
                }
                let takes_admin =
                    !granted && held.contains(&role) && role_info.permissions.contains(Permissions::ADMINISTRATOR);
                let without = Without { grant: Some((&uid, role)), ..Default::default() };
                check!(!takes_admin || self.keeps_an_admin(without).await?);
                let stored = ctx.db.set_member_role(&uid, role, granted).await?;
                if stored {
                    let verb = if granted { "gave" } else { "took" };
                    tracing::info!(uid = %self.uid, target = %uid, role, "{verb} role '{}'", role_info.name);
                }
                // Every device they're on.
                let live = ctx.hub.update_identity(&uid, |u| {
                    u.roles.retain(|r| *r != role);
                    if granted {
                        u.roles.push(role);
                    }
                });
                if stored || !live.is_empty() {
                    member.roles = ctx.db.member_roles(&uid).await?;
                    // Everyone hears this, so not for someone invisible.
                    if ctx.hub.seen_online(&uid) {
                        member.last_seen = crate::db::now();
                    }
                    ctx.hub.broadcast(&ServerMsg::MemberUpdated(member), None);
                }
                if !live.is_empty() {
                    self.enforce_connect_voice(&roles);
                }
            }
            AdminAction::PruneMembers { days, include_roles, dry_run } => {
                check!(self.need(&rank, Permissions::PRUNE_MEMBERS));
                let days = days.clamp(MIN_PRUNE_DAYS, MAX_PRUNE_DAYS);
                let cutoff = crate::db::now() - i64::from(days) * 86_400;
                // Never the pruner, nor anyone online. Members holding an administrator role are
                // never candidates, so a prune can't leave the server without one.
                let mut exclude: Vec<String> = ctx.hub.users().into_iter().map(|u| u.uid).collect();
                exclude.push(self.uid.clone());
                let uids = ctx.db.prune_candidates(cutoff, include_roles, &rank, &roles, &exclude).await?;
                if dry_run {
                    self.send(ServerMsg::PruneResult { count: uids.len() as u32, dry_run: true });
                    return Ok(());
                }
                let removed = ctx.db.prune_members(&uids, cutoff).await?;
                tracing::info!(
                    uid = %self.uid,
                    days,
                    include_roles,
                    "pruned {} members: {}",
                    removed.len(),
                    removed.join(", ")
                );
                self.send(ServerMsg::PruneResult { count: removed.len() as u32, dry_run: false });
                if !removed.is_empty() {
                    ctx.hub.broadcast(&ServerMsg::MembersRemoved { uids: removed }, None);
                }
            }
            AdminAction::ServerUpdate { install } => {
                check!(self.need(&rank, Permissions::ADMINISTRATOR));
                crate::update::request(&ctx, self.tx.clone(), install);
            }
        }
        Ok(())
    }

    /// The flood limit and the channel's slow mode, checked in memory. Refuses with
    /// [`ServerMsg::TextTooSoon`] and returns false when it's too soon.
    async fn text_allowed(&self, channel: ChannelId) -> anyhow::Result<bool> {
        let bypass = self.me().is_some_and(|u| u.permissions(&self.ctx.roles()).has(Permissions::BYPASS_SLOW_MODE));
        match crate::slow_mode::check(&self.ctx, &self.uid, channel, bypass).await? {
            Some((retry_after_ms, reason)) => {
                self.send(ServerMsg::TextTooSoon { channel, retry_after_ms, reason });
                Ok(false)
            }
            None => Ok(true),
        }
    }

    /// Who a message from us may ping, of those it asks to.
    async fn checked(&self, body: &str, people: Vec<String>, roles: Vec<RoleId>) -> anyhow::Result<Pings> {
        let all_roles = self.ctx.roles();
        let everyone = self.me().is_some_and(|me| me.permissions(&all_roles).has(Permissions::MENTION_EVERYONE));
        Ok(Pings {
            people: checked_pings(&self.ctx, body, people).await?,
            // Without the permission `@everyone` stays plain text, as on Discord.
            mass: mention::mass(body).filter(|_| everyone),
            roles: checked_role_pings(body, roles, &all_roles, everyone),
        })
    }

    /// True if I hold `need` under the current roles; otherwise tells the client what's missing.
    fn require(&self, need: Permissions) -> bool {
        let roles = self.ctx.roles();
        self.me().is_some_and(|u| self.need(&u.hierarchy(&roles), need))
    }

    /// True if `rank` includes `need`; otherwise tells the client what's missing.
    fn need(&self, rank: &Hierarchy, need: Permissions) -> bool {
        if rank.perms.has(need) {
            return true;
        }
        let label = permission_info(need).map_or("required", |p| p.label);
        self.error(format!("you need the {label} permission to do that"));
        false
    }

    /// True if `rank` may put `perms` on a role; otherwise names one they lack.
    fn may_grant(&self, rank: &Hierarchy, perms: Permissions) -> bool {
        if rank.may_grant(perms) {
            return true;
        }
        match perms.expand().iter().find(|p| !rank.perms.has(p.perm)) {
            Some(p) => self.error(format!("you can't grant the {} permission because you don't have it", p.label)),
            None => self.error("you can't grant permissions you don't have"),
        }
        false
    }

    /// True if `rank` outranks `role`; otherwise says it doesn't.
    fn outranks_role(&self, rank: &Hierarchy, role: &Role) -> bool {
        if rank.outranks_role(role) {
            return true;
        }
        let how = if role.position > rank.top { "above yours" } else { "level with your highest role" };
        self.error(format!("the {} role is ranked {how}", role.name));
        false
    }

    /// True if `rank` outranks someone called `name` ranked `theirs`; otherwise says they don't.
    fn outranks_member(&self, rank: &Hierarchy, name: &str, theirs: &Hierarchy) -> bool {
        if rank.outranks_member(theirs) {
            return true;
        }
        let how = if theirs.top > rank.top { "above" } else { "level with" };
        self.error(format!("{name} is ranked {how} you"));
        false
    }

    fn find_role<'a>(&self, roles: &'a [Role], id: RoleId) -> Option<&'a Role> {
        let role = roles.iter().find(|r| r.id == id);
        if role.is_none() {
            self.error("no such role");
        }
        role
    }

    /// True unless `without` would leave nobody (connected or not) with `ADMINISTRATOR` when
    /// somebody has it now. Otherwise explains.
    async fn keeps_an_admin(&self, without: Without<'_>) -> anyhow::Result<bool> {
        let db = &self.ctx.db;
        if db.admin_count(without).await? > 0 || db.admin_count(Without::default()).await? == 0 {
            return Ok(true);
        }
        self.error(
            "that would leave nobody with the Administrator permission, and nobody could manage the server; \
             give it to someone else first",
        );
        Ok(false)
    }

    /// Reloads the role cache and sends everyone the new list.
    async fn roles_changed(&self) -> anyhow::Result<Arc<Vec<Role>>> {
        let roles = self.ctx.reload_roles().await?;
        self.ctx.hub.broadcast(&ServerMsg::RolesUpdated(roles.to_vec()), None);
        Ok(roles)
    }

    /// Takes anyone who can no longer connect to voice out of their voice channel.
    fn enforce_connect_voice(&self, roles: &[Role]) {
        for info in self.ctx.hub.evict_voice_unless(|u| u.permissions(roles).has(Permissions::CONNECT_VOICE)) {
            self.ctx.video.moved(&self.ctx.hub, info.session, None);
        }
    }

    /// True for no category or one that exists. Otherwise tells the client and returns false.
    async fn category_ok(&self, category: Option<CategoryId>) -> anyhow::Result<bool> {
        match category {
            Some(id) if !self.ctx.db.category_exists(id).await? => {
                self.error("no such category");
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    /// Kicks or bans a person `rank` outranks: every session of the identity `target` belongs
    /// to, since the member list shows each person once however many devices they're on.
    async fn remove_user(
        &self,
        rank: &Hierarchy,
        roles: &[Role],
        target: SessionId,
        reason: String,
        ban: bool,
    ) -> anyhow::Result<()> {
        if !self.need(rank, if ban { Permissions::BAN_MEMBERS } else { Permissions::KICK_MEMBERS }) {
            return Ok(());
        }
        let Some(info) = self.ctx.hub.user(target) else {
            self.error("that user has left");
            return Ok(());
        };
        if info.uid == self.uid {
            self.error("you can't remove yourself");
            return Ok(());
        }
        if !self.outranks_member(rank, &info.nickname, &info.hierarchy(roles)) {
            return Ok(());
        }
        if ban && !self.keeps_an_admin(Without { member: Some(&info.uid), ..Default::default() }).await? {
            return Ok(());
        }
        let reason = match reason.trim() {
            "" => if ban { "banned by an admin" } else { "kicked by an admin" }.to_owned(),
            r => r.chars().take(200).collect(),
        };
        // Banned first, so a device reconnecting meanwhile is refused.
        if ban {
            self.ctx.db.ban(&info.uid, &reason).await?;
            // Tells member lists to drop them.
            if let Some(member) = self.ctx.db.member(&info.uid).await? {
                self.ctx.hub.broadcast(&ServerMsg::MemberUpdated(member), None);
            }
        }
        for session in self.ctx.hub.sessions_of(&info.uid) {
            let _ = session.tx.send(ServerMsg::Kicked { reason: reason.clone(), banned: ban });
            close_soon(session.conn, b"removed by an admin");
        }
        Ok(())
    }

    async fn broadcast_categories(&self) -> anyhow::Result<()> {
        let categories = self.ctx.db.categories().await?;
        self.ctx.hub.broadcast(&ServerMsg::CategoriesUpdated(categories), None);
        Ok(())
    }

    async fn broadcast_channels(&self) -> anyhow::Result<()> {
        let channels = self.ctx.db.channels().await?;
        self.ctx.slow_mode.set_channels(&channels);
        self.ctx.hub.broadcast(&ServerMsg::ChannelsUpdated(channels), None);
        Ok(())
    }
}

/// Closes a connection after a moment, so a [`ServerMsg::Kicked`] queued just before gets out.
/// IRC sessions (`None`) close themselves when they see the `Kicked`.
pub(crate) fn close_soon(link: Option<Link>, why: &'static [u8]) {
    let Some(link) = link else { return };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        link.close(why);
    });
}

/// For a client before [`emoji::TOKENS_SINCE`]: the server's emoji in messages as `:name:`,
/// which it reads by name.
fn untag_emoji(msg: &mut ServerMsg, ctx: &Ctx) {
    let messages = match msg {
        ServerMsg::Text(m) | ServerMsg::MessageEdited(m) => std::slice::from_mut(m),
        ServerMsg::History { messages, .. } | ServerMsg::HistoryBefore { messages, .. } => messages.as_mut_slice(),
        _ => return,
    };
    let list = ctx.config().custom_emoji();
    for m in messages {
        m.body = emoji::untag(&m.body, &list);
        if let Some(original) = m.reply.as_mut().and_then(|r| r.original.as_mut()) {
            original.snippet = emoji::untag(&original.snippet, &list);
        }
    }
}

/// A client from before the self-describing protocol (version 15 or older): read its hello
/// without decoding it and answer in its own encoding, so it says to update instead of failing
/// to connect.
async fn reject_legacy(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    conn: &quinn::Connection,
) -> anyhow::Result<()> {
    timeout(HANDSHAKE_TIMEOUT, fireside_proto::read_raw_frame(recv)).await.context("no hello")??;
    tracing::info!(remote = %conn.remote_address(), "rejected: client predates protocol v{MIN_PROTOCOL_VERSION}");
    let _ = send.write_all(&fireside_proto::legacy_rejection()).await;
    let _ = send.finish();
    let _ = timeout(Duration::from_secs(2), conn.closed()).await;
    Ok(())
}

async fn reject(send: &mut (impl AsyncWrite + Unpin), link: &Link, reason: RejectReason) -> anyhow::Result<()> {
    tracing::info!(remote = %link.remote_address(), "rejected: {reason}");
    let _ = write_frame(send, &ServerMsg::Rejected(reason)).await;
    let _ = send.shutdown().await;
    // Give the frame time to arrive before the connection drops.
    let _ = timeout(Duration::from_secs(2), link.closed()).await;
    Ok(())
}

/// Of the identities a message asks to ping, those its body names: by their nickname now if
/// they're online, else the one they last used. Each once, at most [`MAX_PINGS`]. This keeps
/// anyone from pinging people the text doesn't show.
pub(crate) async fn checked_pings(ctx: &Ctx, body: &str, asked: Vec<String>) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for uid in asked.into_iter().take(MAX_PINGS) {
        if out.contains(&uid) {
            continue;
        }
        let nickname = match ctx.hub.user_by_uid(&uid) {
            Some(user) => Some(user.nickname),
            None => ctx.db.member(&uid).await?.filter(|m| !m.banned).map(|m| m.nickname),
        };
        if nickname.is_some_and(|n| mention::mentions(body, &n)) {
            out.push(uid);
        }
    }
    Ok(out)
}

/// Of the roles a message asks to ping, those it may: named in the body as `@Role`, not
/// `@everyone`, and mentionable unless the author has `MENTION_EVERYONE`. Each once, at most
/// [`MAX_PINGS`].
pub(crate) fn checked_role_pings(body: &str, asked: Vec<RoleId>, roles: &[Role], everyone: bool) -> Vec<RoleId> {
    let mut out: Vec<RoleId> = Vec::new();
    for id in asked.into_iter().take(MAX_PINGS) {
        let Some(role) = roles.iter().find(|r| r.id == id && !r.is_everyone()) else { continue };
        let named = mention::find(body, &[role.name.as_str()]).iter().any(|m| body[m.range.start..].starts_with('@'));
        if named && (role.mentionable || everyone) && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::RwLock;

    use super::*;
    use crate::config::Config;
    use crate::db::Db;

    /// A server with a fresh database in a temp file, removed when the guard drops.
    pub(crate) struct Server {
        pub(crate) ctx: Arc<Ctx>,
        path: std::path::PathBuf,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.path.display()));
            }
        }
    }

    pub(crate) async fn server() -> Server {
        let mut tag = [0u8; 8];
        getrandom::fill(&mut tag).unwrap();
        let path = std::env::temp_dir().join(format!("fireside-conn-test-{}.db", hex::encode(tag)));
        let db = Db::open(&path).await.unwrap();
        let ctx = Arc::new(Ctx {
            config: RwLock::new(Config::default()),
            config_path: path.with_extension("toml"),
            roles: RwLock::new(Arc::new(db.roles().await.unwrap())),
            role_lock: Default::default(),
            db,
            hub: Default::default(),
            slow_mode: Default::default(),
            video: Default::default(),
            irc: Default::default(),
            scheduler: Default::default(),
            updater: Default::default(),
        });
        Server { ctx, path }
    }

    /// The Administrator role the first migration makes.
    const ADMIN_ROLE: RoleId = 1;

    /// One device of `uid`, signed in as the handshake would leave it, with its outbound queue.
    pub(crate) struct Device {
        client: Client,
        rx: mpsc::UnboundedReceiver<ServerMsg>,
    }

    impl Device {
        pub(crate) async fn connect(ctx: &Arc<Ctx>, uid: &str, admin: bool) -> Self {
            let first_seen = ctx.db.upsert_user(uid, &[0; 32], uid, 8).await.unwrap().first_seen;
            if admin {
                ctx.db.set_member_role(uid, ADMIN_ROLE, true).await.unwrap();
            }
            let session = ctx.hub.next_session_id();
            let info = UserInfo {
                session,
                uid: uid.into(),
                nickname: uid.into(),
                avatar: None,
                roles: if admin { vec![ADMIN_ROLE] } else { Vec::new() },
                first_seen,
                voice_channel: None,
                voice: VoiceState::default(),
                security_level: 8,
                profile: UserProfile::default(),
                public_key: [0; 32],
                presence: Default::default(),
                idle: false,
            };
            let (tx, rx) = mpsc::unbounded_channel();
            ctx.hub.register(info, tx.clone(), None, 100).unwrap();
            Self { client: Client::new(session, uid.into(), tx, ctx.clone()), rx }
        }

        fn session(&self) -> SessionId {
            self.client.session
        }

        pub(crate) async fn send(&mut self, msg: ClientMsg) {
            self.client.handle(msg, &mut VecDeque::new()).await.unwrap();
        }

        /// Everything queued for this device so far.
        pub(crate) fn received(&mut self) -> Vec<ServerMsg> {
            std::iter::from_fn(|| self.rx.try_recv().ok()).collect()
        }
    }

    fn kicked(msgs: &[ServerMsg]) -> Option<bool> {
        msgs.iter().find_map(|m| match m {
            ServerMsg::Kicked { banned, .. } => Some(*banned),
            _ => None,
        })
    }

    /// `(session, voice channel)` of every `UserUpdated`, in order.
    fn voice_updates(msgs: &[ServerMsg]) -> Vec<(SessionId, Option<ChannelId>)> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::UserUpdated(u) => Some((u.session, u.voice_channel)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn emoji_go_in_by_id_and_older_clients_get_names() {
        let s = server().await;
        s.ctx
            .update_config(|c| {
                let id = c.new_emoji_id();
                c.emoji.insert("parrot".into(), crate::config::Emoji { id, image: "ab".repeat(32) });
            })
            .unwrap();
        let general = s.ctx.db.channels().await.unwrap().into_iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let body = "hi :Parrot: `:parrot:`".to_owned();
        let text = |body: &str, reply_to| ClientMsg::SendText {
            channel: general,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to,
        };
        admin.send(text(&body, None)).await;
        let sent = admin.received().into_iter().find(|m| matches!(m, ServerMsg::Text(_))).unwrap();
        let ServerMsg::Text(m) = &sent else { unreachable!() };
        assert_eq!(m.body, "hi <:parrot:1> `:parrot:`");

        // Renamed, it's still that emoji; a client from before tokens reads its new name.
        admin.send(ClientMsg::Admin(AdminAction::RenameEmoji { from: "parrot".into(), to: "bird".into() })).await;
        let mut old = sent.clone();
        untag_emoji(&mut old, &s.ctx);
        let ServerMsg::Text(m) = old else { unreachable!() };
        assert_eq!(m.body, "hi :bird: `:parrot:`");
        // So do older history and a reply's preview of it.
        admin.send(text("same", Some(m.id))).await;
        let messages = s.ctx.db.history(general).await.unwrap();
        let mut history = ServerMsg::HistoryBefore { channel: general, before: 0, messages, start: true };
        untag_emoji(&mut history, &s.ctx);
        let ServerMsg::HistoryBefore { messages, .. } = history else { unreachable!() };
        assert_eq!(messages[0].body, "hi :bird: `:parrot:`");
        let original = messages[1].reply.as_ref().and_then(|r| r.original.as_ref()).unwrap();
        assert_eq!(original.snippet, "hi :bird: `:parrot:`");

        // Edits go in by id too; the same text by its new name is no change.
        let edit = |body: &str| ClientMsg::EditMessage {
            channel: general,
            message: messages[0].id,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
        };
        admin.received();
        admin.send(edit("hi :bird: `:parrot:`")).await;
        assert!(!admin.received().iter().any(|m| matches!(m, ServerMsg::MessageEdited(_))));
        admin.send(edit("bye :Bird:")).await;
        let edited = admin.received().into_iter().find(|m| matches!(m, ServerMsg::MessageEdited(_))).unwrap();
        let ServerMsg::MessageEdited(m) = &edited else { unreachable!() };
        assert_eq!(m.body, "bye <:bird:1>");
        let mut old = edited.clone();
        untag_emoji(&mut old, &s.ctx);
        let ServerMsg::MessageEdited(m) = old else { unreachable!() };
        assert_eq!(m.body, "bye :bird:");
    }

    #[tokio::test]
    async fn kicking_someone_removes_every_device() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let (mut phone, mut pc) =
            (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "ash", false).await);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;

        // Kicking either device's row kicks the person.
        admin.send(ClientMsg::Admin(AdminAction::Kick { session: pc.session(), reason: String::new() })).await;
        assert_eq!(kicked(&phone.received()), Some(false));
        assert_eq!(kicked(&pc.received()), Some(false));
        assert_eq!(kicked(&misty.received()), None);
        assert_eq!(kicked(&admin.received()), None);
    }

    #[tokio::test]
    async fn only_administrators_can_update_the_server() {
        let s = server().await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        ash.send(ClientMsg::Admin(AdminAction::ServerUpdate { install: true })).await;
        tokio::task::yield_now().await;
        let msgs = ash.received();
        assert!(msgs.iter().any(|m| matches!(m, ServerMsg::Error { .. })), "{msgs:?}");
        assert!(!msgs.iter().any(|m| matches!(m, ServerMsg::ServerUpdate(_))), "{msgs:?}");
    }

    #[tokio::test]
    async fn banning_someone_removes_every_device_and_refuses_them() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let (mut phone, mut irc) =
            (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "ash", false).await);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;

        admin.send(ClientMsg::Admin(AdminAction::Ban { session: phone.session(), reason: "spam".into() })).await;
        assert_eq!(kicked(&phone.received()), Some(true));
        assert_eq!(kicked(&irc.received()), Some(true));
        assert_eq!(kicked(&misty.received()), None);
        // A device connecting again is refused.
        assert_eq!(s.ctx.db.upsert_user("ash", &[0; 32], "ash", 8).await.unwrap().ban, Some("spam".into()));
    }

    #[tokio::test]
    async fn admins_cant_remove_themselves_from_another_device() {
        let s = server().await;
        let mut pc = Device::connect(&s.ctx, "admin", true).await;
        let mut laptop = Device::connect(&s.ctx, "admin", true).await;
        pc.send(ClientMsg::Admin(AdminAction::Kick { session: laptop.session(), reason: String::new() })).await;
        assert!(pc.received().iter().any(|m| matches!(m, ServerMsg::Error { .. })));
        assert_eq!(kicked(&laptop.received()), None);
    }

    #[tokio::test]
    async fn joining_voice_moves_you_off_your_other_device() {
        let s = server().await;
        let lounge = s.ctx.db.create_channel("Lounge", ChannelKind::Voice, None).await.unwrap();
        let (mut phone, mut pc) =
            (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "ash", false).await);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;

        phone.send(ClientMsg::JoinVoice { channel: lounge }).await;
        misty.send(ClientMsg::JoinVoice { channel: lounge }).await;
        let _ = (phone.received(), pc.received(), misty.received());

        pc.send(ClientMsg::JoinVoice { channel: lounge }).await;
        // The phone is told why, before the update that takes it out.
        let at_phone = phone.received();
        assert_eq!(at_phone.first(), Some(&ServerMsg::VoiceMovedElsewhere { session: pc.session() }));
        // Everyone sees the phone leave before the PC joins, so Ash is never in voice twice.
        let expected = [(phone.session(), None), (pc.session(), Some(lounge))];
        assert_eq!(voice_updates(&at_phone), expected);
        assert_eq!(voice_updates(&misty.received()), expected);
        assert!(!pc.received().iter().any(|m| matches!(m, ServerMsg::VoiceMovedElsewhere { .. })));
        assert_eq!(s.ctx.hub.user(phone.session()).unwrap().voice_channel, None);
        assert_eq!(s.ctx.hub.user(misty.session()).unwrap().voice_channel, Some(lounge));
    }

    #[tokio::test]
    async fn profile_and_server_mute_belong_to_the_person() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let (mut phone, pc) =
            (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "ash", false).await);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;

        let profile = UserProfile { bio: "hi".into(), ..Default::default() };
        phone.send(ClientMsg::SetProfile { nickname: "Ash K".into(), avatar: None, profile }).await;
        for device in [&phone, &pc] {
            let info = s.ctx.hub.user(device.session()).unwrap();
            assert_eq!((info.nickname.as_str(), info.profile.bio.as_str()), ("Ash K", "hi"));
        }
        let renamed: Vec<SessionId> = misty
            .received()
            .iter()
            .filter_map(|m| match m {
                ServerMsg::UserUpdated(u) if u.nickname == "Ash K" => Some(u.session),
                _ => None,
            })
            .collect();
        assert_eq!(renamed, [phone.session(), pc.session()]);

        admin
            .send(ClientMsg::Admin(AdminAction::SetUserVoice {
                session: phone.session(),
                server_mute: true,
                server_deaf: false,
            }))
            .await;
        assert!(s.ctx.hub.user(pc.session()).unwrap().voice.server_mute);
        assert!(!s.ctx.hub.user(misty.session()).unwrap().voice.server_mute);
    }
}
