//! One client connection: handshake, then control messages and voice relay.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use bytes::Bytes;
use fireside_identity::PublicIdentity;
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, AdminAction, CategoryId, ChannelId, ChannelKind, ClientMsg, ImageHash,
    MAX_CATEGORIES, MAX_CATEGORY_NAME_CHARS, MAX_CHANNEL_NAME_CHARS, MAX_CHANNELS, MAX_MOTD_CHARS,
    MAX_SERVER_NAME_CHARS, MAX_TEXT_LEN, PROTOCOL_VERSION, RejectReason, ServerMsg, SessionId, TextLimit, UserInfo,
    UserProfile, VoiceState, clean_name, clean_nickname, clean_topic, emoji, image, profile, read_frame, voice,
    write_frame,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::Ctx;
use crate::slow_mode::Verdict;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages waiting on an image upload, per connection. Older ones are dropped.
const MAX_AWAITING: usize = 4;
/// Typing notices are passed on at most this often per connection.
const TYPING_MIN_GAP: Duration = Duration::from_secs(1);
/// Ids of recently posted messages remembered per session (see [`Client::take_sent_texts`]).
const MAX_SENT_TEXTS: usize = 32;

pub async fn handle(incoming: quinn::Incoming, ctx: Arc<Ctx>) -> anyhow::Result<()> {
    let conn = incoming.await.context("QUIC handshake")?;
    let remote = conn.remote_address();
    let (mut send, mut recv) = timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await.context("no control stream")??;
    let hello: ClientMsg = timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv)).await.context("no hello")??;
    let ClientMsg::Hello { version, public_key, counter, nickname, avatar, signature, privilege_key, profile } = hello
    else {
        bail!("first message wasn't Hello");
    };

    // Everything below either rejects with a reason or ends in Welcome.
    macro_rules! reject {
        ($reason:expr) => {
            return reject(&mut send, &conn, $reason).await
        };
    }

    if version != PROTOCOL_VERSION {
        reject!(RejectReason::VersionMismatch { server: PROTOCOL_VERSION });
    }
    let Some(nickname) = clean_nickname(&nickname) else {
        reject!(RejectReason::InvalidNickname);
    };
    let Ok(identity) = PublicIdentity::new(&public_key, counter) else {
        reject!(RejectReason::BadSignature);
    };
    let mut keying = [0u8; AUTH_EXPORTER_LEN];
    conn.export_keying_material(&mut keying, AUTH_EXPORTER_LABEL, b"")
        .map_err(|_| anyhow::anyhow!("TLS keying material export failed"))?;
    if identity.verify_session(&keying, &signature).is_err() {
        reject!(RejectReason::BadSignature);
    }
    let level = identity.security_level();
    let min_level = ctx.config().min_security_level;
    if level < min_level {
        reject!(RejectReason::SecurityLevelTooLow { required: min_level, have: level });
    }

    let uid = identity.uid().to_string();
    if let Some(reason) = ctx.db.upsert_user(&uid, &public_key, &nickname).await? {
        reject!(RejectReason::Banned { reason });
    }
    if let Some(token) = privilege_key.filter(|t| !t.trim().is_empty()) {
        match ctx.db.redeem_privilege_key(&token, &uid).await? {
            Some(group) => tracing::info!(%uid, "redeemed privilege key for group '{group}'"),
            None => tracing::info!(%uid, "privilege key was invalid or already used"),
        }
    }
    let groups = ctx.db.groups(&uid).await?;
    // A bad profile shouldn't lock anyone out: connect with an empty one and say why.
    let (profile, profile_error) = match profile::clean_profile(&profile) {
        Ok(profile) => (profile, None),
        Err(why) => (UserProfile::default(), Some(format!("your profile wasn't accepted: {why}"))),
    };
    // Stored before registering, so a failed write can't leave a member nobody removes.
    ctx.db.set_profile(&uid, &profile).await?;
    ctx.db.set_security_level(&uid, level).await?;

    // An avatar the server hasn't seen is uploaded after the welcome; until then, none.
    let avatar_known = match &avatar {
        Some(hash) => ctx.db.has_image(hash).await?,
        None => true,
    };
    let session = ctx.hub.next_session_id();
    let me = UserInfo {
        session,
        uid: uid.clone(),
        nickname: nickname.clone(),
        avatar: avatar.filter(|_| avatar_known),
        groups: groups.clone(),
        voice_channel: None,
        voice: VoiceState::default(),
        security_level: level,
        profile: profile.clone(),
        public_key,
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMsg>();
    // Config guards are taken into locals so none is held across an await.
    let max_clients = ctx.config().max_clients;
    let server = ctx.config().server_info();
    let (channels, categories) = (ctx.db.channels().await?, ctx.db.categories().await?);
    let snapshot = (channels.clone(), categories.clone());
    // Other devices of the same identity stay connected: each connection is its own session.
    // The welcome is queued under the registration lock, so it's this session's first message.
    let welcome = |users: &[UserInfo]| {
        let users = users.to_vec();
        Some(ServerMsg::Welcome { session, server, groups: groups.clone(), channels, users, categories })
    };
    if ctx.hub.register_with(me, tx.clone(), Some(conn.clone()), max_clients, welcome).is_err() {
        reject!(RejectReason::ServerFull);
    }
    // A ban that landed after the check above swept the sessions before this one registered.
    // Nothing has been written yet, so it's refused like any banned connection.
    let banned = ctx.db.ban_reason(&uid).await;
    if !matches!(banned, Ok(None)) {
        if ctx.hub.remove(session).is_some() {
            ctx.hub.broadcast(&ServerMsg::UserLeft { session }, None);
        }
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
    let _ = tx.send(ServerMsg::ScreenShareLimits(ctx.config().screen_share.limits()));
    let _ = tx.send(ServerMsg::ScreenShares(ctx.video.list()));
    crate::dm::deliver_pending(&ctx, &uid, &tx).await?;
    // The newest connection's nickname, profile and groups (a privilege key may just have added
    // one) are the identity's now, as they are in the database: bring its other sessions up to
    // date. An avatar still waiting for its upload follows once it arrives.
    ctx.hub.update_identity(&uid, |u| {
        u.nickname.clone_from(&nickname);
        u.profile.clone_from(&profile);
        u.groups.clone_from(&groups);
        if avatar_known {
            u.avatar = avatar;
        }
    });
    ctx.db.set_avatar(&uid, &nickname, avatar.as_ref().filter(|_| avatar_known)).await?;
    tracing::info!(%remote, %uid, session, "{nickname} connected (security level {level})");

    // Writer: drains the outbound queue into the control stream.
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_frame(&mut send, &msg).await.is_err() {
                break;
            }
        }
    });
    // Voice: forward each datagram to the sender's voice channel.
    let voice_task = tokio::spawn({
        let (conn, ctx) = (conn.clone(), ctx.clone());
        async move {
            while let Ok(packet) = conn.read_datagram().await {
                if voice::decode_outgoing(&packet).is_none() || packet.len() > 2 + voice::MAX_OPUS_PAYLOAD {
                    continue;
                }
                let peers = ctx.hub.voice_peers(session);
                if peers.is_empty() {
                    continue;
                }
                let relayed = Bytes::from(voice::relay(session, &packet));
                for peer in peers {
                    // Datagrams are fire-and-forget: a full buffer just drops the packet.
                    let _ = peer.send_datagram(relayed.clone());
                }
            }
        }
    });

    // Screen share frames: one unidirectional stream each.
    let video_task = tokio::spawn(crate::video::receive(conn.clone(), session, ctx.clone()));

    let mut client = Client::new(session, uid.clone(), tx.clone(), ctx.clone());
    client.public_key = public_key;
    if let (Some(hash), false) = (avatar, avatar_known) {
        let msg = ClientMsg::SetProfile { nickname: nickname.clone(), avatar: Some(hash), profile };
        client.await_image(hash, msg);
    }
    let result = client.run(&mut recv).await;

    voice_task.abort();
    video_task.abort();
    ctx.video.moved(&ctx.hub, session, None);
    drop(client);
    drop(tx);
    if ctx.hub.remove(session).is_some() {
        ctx.hub.broadcast(&ServerMsg::UserLeft { session }, None);
    }
    writer.abort();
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
    /// Ids of text messages this session posted, for the IRC gateway to tell its own echoes from
    /// the same identity's messages sent from another device. Drained with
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

    /// Ids of the text messages posted since the last call.
    pub(crate) fn take_sent_texts(&mut self) -> Vec<i64> {
        std::mem::take(&mut self.sent_texts)
    }

    async fn run(&mut self, recv: &mut quinn::RecvStream) -> anyhow::Result<()> {
        loop {
            let msg: ClientMsg = match read_frame(recv).await {
                Ok(msg) => msg,
                Err(fireside_proto::FrameError::Closed) => return Ok(()),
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

    /// Joins a voice channel, taking this identity's other devices out of voice first. The hub
    /// tells everyone, in order.
    fn join_voice(&self, channel: ChannelId) {
        let ctx = &self.ctx;
        let change = ctx.hub.join_voice(self.session, channel);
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
            ClientMsg::Hello { .. } => self.error("already authenticated"),
            ClientMsg::JoinVoice { channel } => {
                if ctx.db.channel_kind(channel).await? != Some(ChannelKind::Voice) {
                    self.error("not a voice channel");
                } else {
                    self.join_voice(channel);
                }
            }
            ClientMsg::LeaveVoice => self.update_me(|u| u.voice_channel = None),
            ClientMsg::SendText { channel, body } => {
                let body = body.trim();
                if body.is_empty() || body.len() > MAX_TEXT_LEN {
                    self.error("message is empty or too long");
                } else if !self.text_allowed(channel).await? {
                    // Refused with the wait; nothing stored.
                } else if ctx.db.channel_kind(channel).await? != Some(ChannelKind::Text) {
                    self.error("not a text channel");
                } else if let Some(me) = self.me() {
                    let message = ctx.db.insert_message(channel, &self.uid, &me.nickname, body).await?;
                    // Only the IRC gateway drains these; keep the app's from piling up.
                    if self.sent_texts.len() >= MAX_SENT_TEXTS {
                        self.sent_texts.remove(0);
                    }
                    self.sent_texts.push(message.id);
                    ctx.hub.broadcast(&ServerMsg::Text(message), None);
                }
            }
            ClientMsg::FetchHistory { channel } => {
                let messages = ctx.db.history(channel).await?;
                self.send(ServerMsg::History { channel, messages });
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
            ClientMsg::StartScreenShare(request) => {
                let limits = ctx.config().screen_share.limits();
                if let Err(e) = ctx.video.start(&ctx.hub, self.session, request, limits) {
                    self.send(ServerMsg::ScreenShareStopped { reason: e.to_string() });
                }
            }
            ClientMsg::StopScreenShare => ctx.video.stop(&ctx.hub, self.session, None),
            ClientMsg::WatchScreenShare { session } => {
                if let Err(e) = ctx.video.watch(&ctx, self.session, session) {
                    self.error(e.to_string());
                }
            }
            ClientMsg::UnwatchScreenShare { session } => ctx.video.unwatch(&ctx.hub, self.session, session),
            ClientMsg::RequestKeyframe { session } => ctx.video.viewer_wants_keyframe(&ctx.hub, self.session, session),
            ClientMsg::Admin(ref action) => {
                if !self.me().is_some_and(|u| u.is_admin()) {
                    self.error("you need to be an admin to do that");
                    return Ok(());
                }
                self.admin(action.clone(), &msg).await?;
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
                    ctx.hub.broadcast(&ServerMsg::Typing { channel, session: self.session }, Some(self.session));
                }
            }
        }
        Ok(())
    }

    async fn admin(&mut self, action: AdminAction, msg: &ClientMsg) -> anyhow::Result<()> {
        let ctx = self.ctx.clone();
        tracing::info!(uid = %self.uid, "admin action: {action:?}");
        match action {
            AdminAction::UpdateServer { name, motd, icon, min_security_level } => {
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
                let Some(name) = clean_name(&name, MAX_CHANNEL_NAME_CHARS) else {
                    self.error("channel name is empty or too long");
                    return Ok(());
                };
                let Some(topic) = clean_topic(&topic) else {
                    self.error("the topic is too long or has more than one line");
                    return Ok(());
                };
                if ctx.db.update_channel(channel, &name, voice, &topic, slow_mode_secs).await? {
                    self.broadcast_channels().await?;
                } else {
                    self.error("no such channel");
                }
            }
            AdminAction::DeleteChannel { channel } => {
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
                ctx.hub.update_identity(&target.uid, |u| {
                    u.voice.server_mute = server_mute;
                    u.voice.server_deaf = server_deaf;
                });
            }
            AdminAction::Kick { session, reason } => self.remove_user(session, reason, false).await?,
            AdminAction::Ban { session, reason } => self.remove_user(session, reason, true).await?,
            AdminAction::CreateCategory { name } => {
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
                if ctx.db.delete_category(category).await? {
                    self.broadcast_categories().await?;
                    self.broadcast_channels().await?;
                } else {
                    self.error("no such category");
                }
            }
            AdminAction::MoveChannel { channel, category, index } => {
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
                if ctx.db.move_category(category, index as usize).await? {
                    self.broadcast_categories().await?;
                } else {
                    self.error("no such category");
                }
            }
            AdminAction::DisconnectVoice { session } => {
                let Some(target) = ctx.hub.user(session) else {
                    self.error("that user has left");
                    return Ok(());
                };
                // Whichever of their devices is in voice.
                for info in ctx.hub.update_identity(&target.uid, |u| u.voice_channel = None) {
                    ctx.video.moved(&ctx.hub, info.session, None);
                }
            }
            AdminAction::AddEmoji { name, image: hash } => {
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
                    if !full {
                        c.emoji.insert(name, image::to_hex(&hash));
                    }
                })?;
                if full {
                    self.error("this server has the most emoji it can have");
                } else {
                    ctx.hub.broadcast(&ServerMsg::ServerUpdated(info), None);
                }
            }
            AdminAction::RenameEmoji { from, to } => {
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
                let name = name.trim().to_ascii_lowercase();
                if ctx.config().emoji.contains_key(&name) {
                    let info = ctx.update_config(|c| {
                        c.emoji.remove(&name);
                    })?;
                    ctx.hub.broadcast(&ServerMsg::ServerUpdated(info), None);
                }
            }
        }
        Ok(())
    }

    /// The flood limit and the channel's slow mode, checked in memory. Refuses with
    /// [`ServerMsg::TextTooSoon`] and returns false when it's too soon.
    async fn text_allowed(&self, channel: ChannelId) -> anyhow::Result<bool> {
        let limits = &self.ctx.slow_mode;
        let too_soon = |retry_after_ms, reason| {
            self.send(ServerMsg::TextTooSoon { channel, retry_after_ms, reason });
            Ok(false)
        };
        if let Err(wait) = limits.flood(&self.uid, std::time::Instant::now()) {
            return too_soon(wait, TextLimit::Flood);
        }
        let admin = self.me().is_some_and(|u| u.is_admin());
        let mut verdict = limits.try_send(&self.uid, channel, admin, now_ms());
        if verdict == Verdict::Lookup {
            // First message here since the server started: a restart mustn't reset the wait.
            let last = self.ctx.db.last_message_at(channel, &self.uid).await?;
            // The database keeps whole seconds; assume the end of that second.
            limits.seed(&self.uid, channel, last.map(|secs| secs.saturating_mul(1000).saturating_add(999)));
            verdict = limits.try_send(&self.uid, channel, admin, now_ms());
        }
        match verdict {
            Verdict::Wait(ms) => too_soon(ms, TextLimit::SlowMode),
            Verdict::Send | Verdict::Lookup => Ok(true),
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

    /// Kicks or bans a person: every session of the identity `target` belongs to, since the
    /// member list shows each person once however many devices they're on.
    async fn remove_user(&self, target: SessionId, reason: String, ban: bool) -> anyhow::Result<()> {
        let Some(info) = self.ctx.hub.user(target) else {
            self.error("that user has left");
            return Ok(());
        };
        if info.uid == self.uid {
            self.error("you can't remove yourself");
            return Ok(());
        }
        let reason = match reason.trim() {
            "" => if ban { "banned by an admin" } else { "kicked by an admin" }.to_owned(),
            r => r.chars().take(200).collect(),
        };
        // Banned first, so a device reconnecting meanwhile is refused.
        if ban {
            self.ctx.db.ban(&info.uid, &reason).await?;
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

/// Wall-clock Unix milliseconds. Slow mode uses wall time so it can pick up from the database
/// after a restart.
fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Closes a connection after a moment, so a [`ServerMsg::Kicked`] queued just before gets out.
/// IRC sessions (`None`) close themselves when they see the `Kicked`.
fn close_soon(conn: Option<quinn::Connection>, why: &'static [u8]) {
    let Some(conn) = conn else { return };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        conn.close(1u32.into(), why);
    });
}

async fn reject(send: &mut quinn::SendStream, conn: &quinn::Connection, reason: RejectReason) -> anyhow::Result<()> {
    tracing::info!(remote = %conn.remote_address(), "rejected: {reason}");
    let _ = write_frame(send, &ServerMsg::Rejected(reason)).await;
    let _ = send.finish();
    // Give the frame time to arrive before the connection drops.
    let _ = timeout(Duration::from_secs(2), conn.closed()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;

    use fireside_proto::ADMIN_GROUP;

    use super::*;
    use crate::config::Config;
    use crate::db::Db;

    /// A server with a fresh database in a temp file, removed when the guard drops.
    struct Server {
        ctx: Arc<Ctx>,
        path: std::path::PathBuf,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", self.path.display()));
            }
        }
    }

    async fn server() -> Server {
        let mut tag = [0u8; 8];
        getrandom::fill(&mut tag).unwrap();
        let path = std::env::temp_dir().join(format!("fireside-conn-test-{}.db", hex::encode(tag)));
        let ctx = Arc::new(Ctx {
            config: RwLock::new(Config::default()),
            config_path: path.with_extension("toml"),
            db: Db::open(&path).await.unwrap(),
            hub: Default::default(),
            slow_mode: Default::default(),
            video: Default::default(),
            irc: Default::default(),
        });
        Server { ctx, path }
    }

    /// One device of `uid`, signed in as the handshake would leave it, with its outbound queue.
    struct Device {
        client: Client,
        rx: mpsc::UnboundedReceiver<ServerMsg>,
    }

    impl Device {
        async fn connect(ctx: &Arc<Ctx>, uid: &str, admin: bool) -> Self {
            ctx.db.upsert_user(uid, &[0; 32], uid).await.unwrap();
            let session = ctx.hub.next_session_id();
            let info = UserInfo {
                session,
                uid: uid.into(),
                nickname: uid.into(),
                avatar: None,
                groups: if admin { vec![ADMIN_GROUP.into()] } else { Vec::new() },
                voice_channel: None,
                voice: VoiceState::default(),
                security_level: 8,
                profile: UserProfile::default(),
                public_key: [0; 32],
            };
            let (tx, rx) = mpsc::unbounded_channel();
            ctx.hub.register(info, tx.clone(), None, 100).unwrap();
            Self { client: Client::new(session, uid.into(), tx, ctx.clone()), rx }
        }

        fn session(&self) -> SessionId {
            self.client.session
        }

        async fn send(&mut self, msg: ClientMsg) {
            self.client.handle(msg, &mut VecDeque::new()).await.unwrap();
        }

        /// Everything queued for this device so far.
        fn received(&mut self) -> Vec<ServerMsg> {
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
        assert_eq!(s.ctx.db.upsert_user("ash", &[0; 32], "ash").await.unwrap(), Some("spam".into()));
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
