//! One client connection: handshake, then control messages and voice relay.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use fireside_identity::PublicIdentity;
use fireside_proto::audit::{self, AuditChange, AuditEntry, AuditField, AuditKind};
use fireside_proto::bans::{BANS_PAGE, SINCE as BANS_SINCE};
use fireside_proto::perms::{MANAGE_SOUNDBOARD_SINCE, OWNER_SINCE, permission_info};
use fireside_proto::sign_in::SINCE as SIGN_IN_SINCE;
use fireside_proto::timeouts::{self, TIMEOUTS_PAGE};
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, AdminAction, AttachmentId, CategoryId, Channel, ChannelId, ChannelKind,
    ClientMsg, EVERYONE_NAME, FrameError, Hierarchy, ImageHash, JoinMethod, MAX_CATEGORIES, MAX_CATEGORY_NAME_CHARS,
    MAX_CHANNEL_NAME_CHARS, MAX_CHANNELS, MAX_MEMBERS_LISTED, MAX_MOTD_CHARS, MAX_PINGS, MAX_PINS, MAX_PRUNE_DAYS,
    MAX_ROLE_NAME_CHARS, MAX_ROLES, MAX_SERVER_NAME_CHARS, MAX_TEXT_LEN, MIN_PROTOCOL_VERSION, MIN_PRUNE_DAYS, Member,
    MessageId, NameColor, Overwrite, PROTOCOL_VERSION, Permissions, Presence, READS_SINCE, RejectReason, Reply, Role,
    RoleIcon, RoleId, ServerMsg, SessionId, TextMessage, UserInfo, UserProfile, VOICE_CHAT_SINCE, VoiceState,
    attachment, channel_link, clean_color, clean_name, clean_nickname, clean_topic, emoji, image, integration, mention,
    profile, reaction, read_frame, role_color, role_icon, sound, stream_sound, voice, write_frame,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::Ctx;
use crate::audit::{change, person, subject};
use crate::automod;
use crate::bans;
use crate::db::{Moving, Pings, Reacting, Redeemed, Without};
use crate::integrations::Refusal;
use crate::link::{Link, Sparing};
use crate::outbox::{self, Sender};
use crate::sign_in::{self, backups::HandedIn, store::Outcome};
use crate::throttle::{Costly, Throttle};
use crate::timeouts::{Meanwhile, while_timed_out};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages waiting on an image upload, per connection. Older ones are dropped.
const MAX_AWAITING: usize = 4;
/// Typing notices are passed on at most this often per connection.
pub(crate) const TYPING_MIN_GAP: Duration = Duration::from_secs(1);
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
    let ClientMsg::Hello {
        version,
        public_key,
        counter,
        nickname,
        avatar,
        signature,
        privilege_key,
        profile,
        sign_in: code,
    } = hello
    else {
        bail!("first message wasn't Hello");
    };
    let link = link.nudging_with(version);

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
    // Before anything is stored about them.
    let mut account = None;
    // What to tell them about signing in once they're in.
    let mut sign_in_news = None;
    if let (Some(_), Some(code)) = (&ctx.sign_in, code) {
        match ctx.redeem(&uid, &code).await? {
            Some(HandedIn::Account(signed_in)) => account = Some(signed_in),
            Some(HandedIn::Found(found)) => sign_in_news = Some(ServerMsg::IdentityFound { found }),
            // It may have worked just before the connection was lost, and the app is trying again.
            None if ctx.sign_in_state(&uid).await?.is_some_and(|s| s.account.is_some()) => {}
            None => sign_in_news = Some(ServerMsg::SignInFailed { message: sign_in::LINK_EXPIRED.to_owned() }),
        }
    }
    // Someone banned hears that, not that they should sign in.
    if account.is_none()
        && let Some(sign_in) = ctx.sign_in_needed(&uid).await?
        && ctx.db.ban_reason(&uid).await?.is_none()
    {
        if version < SIGN_IN_SINCE {
            reject!(RejectReason::VersionMismatch { server: PROTOCOL_VERSION });
        }
        let provider = sign_in.name().to_owned();
        if let Some(ServerMsg::IdentityFound { found }) = sign_in_news {
            reject!(RejectReason::IdentityFound { provider, found });
        }
        reject!(RejectReason::SignInRequired { provider, url: sign_in.start(&uid) });
    }
    let connected = ctx.db.upsert_user(&uid, &public_key, &nickname, level).await?;
    if let Some(reason) = connected.ban {
        reject!(RejectReason::Banned { reason: bans::reason_for(reason, true, version) });
    }
    ctx.db.note_counter(&uid, counter).await?;
    let first_seen = connected.first_seen;
    // Held until the session is registered, so a role change can't land between a key granting a
    // role, reading their roles, and the hub knowing about them.
    let role_guard = ctx.role_lock.lock().await;
    // Nor can a ban, which holds it too: one that landed since the check above is seen here, before
    // a key is used up, and a later one finds the session registered and ends it.
    if let Some(reason) = ctx.db.ban_reason(&uid).await? {
        drop(role_guard);
        reject!(RejectReason::Banned { reason: bans::reason_for(reason, true, version) });
    }
    if let Some(account) = &account {
        let refused = match ctx.attach_account(&uid, account).await? {
            Outcome::SignedIn { .. } => None,
            Outcome::Banned(reason) => Some((sign_in::banned(&reason), RejectReason::Banned { reason })),
            Outcome::TimedOut(left_secs) => {
                let why = timeouts::account_refusal(left_secs);
                Some(if version < timeouts::SINCE {
                    (why.clone(), RejectReason::Banned { reason: why })
                } else {
                    (why, RejectReason::AccountTimedOut { left_secs })
                })
            }
        };
        if let Some((message, reason)) = refused {
            if ctx.sign_in_needed(&uid).await?.is_some() {
                drop(role_guard);
                reject!(reason);
            }
            sign_in_news = Some(ServerMsg::SignInFailed { message });
        }
    }
    // Until they're signed in: a timeout that starts meanwhile waits for that, so it finds every
    // session and none of what follows comes after it.
    let gate = ctx.timeouts.gate(&uid).await;
    let own_timeout = ctx.timeouts.own(&uid, crate::db::now());
    // Timed out already, they keep the name, picture and profile people know them by.
    let kept = if own_timeout.is_some() { ctx.db.known_user(&uid).await? } else { None };
    let (nickname, avatar, profile) = match kept {
        Some(known) => (known.nickname, known.avatar, known.profile),
        None => (nickname, avatar, profile),
    };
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
    // Stored before registering, so if it fails, nobody sees them come and go.
    ctx.db.set_profile(&uid, &profile).await?;
    let roles = ctx.db.member_roles(&uid).await?;
    // A privilege key or signing in may just have granted a role: the identity's other sessions get it too,
    // whether or not this one gets in, with the channels it shows them.
    if !ctx.hub.update_identity(&uid, |u| u.roles.clone_from(&roles)).is_empty() {
        ctx.resend_channels(Some(&uid)).await;
    }

    // An avatar the server hasn't seen is uploaded after the welcome; until then, none.
    let avatar_known = match &avatar {
        Some(hash) => ctx.db.has_image(hash).await?,
        None => true,
    };
    let presence = ctx.db.presence(&uid).await?;
    let entry_sound = ctx.db.entry_sound(&uid).await?;
    // Everyone here hears of a change on the host now, so all sessions go by the same announcement:
    // told of one the others weren't, this one would miss it being undone.
    let owner = ctx.announce_owner().await?;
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
        entry_sound,
    };
    let (tx, mut rx) = outbox::channel();
    // Config guards are taken into locals so none is held across an await.
    let max_clients = ctx.config().max_clients;
    let server = ctx.config().server_info();
    let all_roles = ctx.roles().to_vec();
    // Only the channels they can see.
    let (channels, categories) = (crate::visible(&ctx.channels(), &all_roles, &me), ctx.db.categories().await?);
    let snapshot = (channels.clone(), categories.clone());
    // Other devices of the same identity stay connected: each connection is its own session.
    // The welcome is queued under the registration lock, so it's this session's first message.
    let welcome = |users: &[UserInfo]| {
        let users = users.to_vec();
        let welcome = ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
            session,
            server,
            roles: all_roles,
            channels,
            users,
            categories,
        };
        crate::welcome::in_frames(welcome, session)
    };
    if ctx.hub.register_with(me, tx.clone(), Some(link.clone()), max_clients, welcome).is_err() {
        drop(role_guard);
        reject!(RejectReason::ServerFull);
    }
    let registered = Registered { ctx: ctx.clone(), session };
    // Under the lock ownership changes are announced under, so a newer one can't be overtaken.
    if let Some(uid) = owner {
        let _ = tx.send(ServerMsg::ServerOwner { uid: Some(uid) });
    }
    // Under the lock timeouts change under, likewise.
    if own_timeout.is_some() {
        let _ = tx.send(ServerMsg::TimedOut(own_timeout));
    }
    drop(role_guard);
    // A channel change between reading the snapshot and registering reached neither the welcome
    // nor this session's broadcasts, so it's sent now. Later changes arrive by broadcast.
    {
        // Under the lock channel and category lists go out under, so a newer one can't be overtaken
        // by this.
        let _channels = ctx.channel_lock.lock().await;
        let categories = ctx.db.categories().await?;
        let channels = ctx.hub.user(session).map(|u| ctx.visible_channels(&u)).unwrap_or_default();
        if (&channels, &categories) != (&snapshot.0, &snapshot.1) {
            let _ = tx.send(ServerMsg::CategoriesUpdated(categories));
            let _ = tx.send(ServerMsg::ChannelsUpdated(channels));
        }
        if let Some(me) = ctx.hub.user(session).filter(|_| !ctx.integrations.is_empty()) {
            let _ = tx.send(ServerMsg::Available(ctx.integrations.available(&ctx, &me)));
        }
    }
    if let Some(gifs) = ctx.config().gifs.offer() {
        let _ = tx.send(ServerMsg::GifSearch(gifs));
    }
    if let Some(message) = profile_error {
        let _ = tx.send(ServerMsg::Error { message });
    }
    if let Some(state) = ctx.sign_in_state(&uid).await? {
        if account.is_some() {
            // It's news to their other devices as well.
            ctx.hub.send_each(Some(&uid), |_| ServerMsg::SignIn(state.clone()));
        } else {
            let _ = tx.send(ServerMsg::SignIn(state));
        }
    }
    if let Some(news) = sign_in_news {
        let _ = tx.send(news);
    }
    let _ = tx.send(ServerMsg::VideoLimits(ctx.video_limits()));
    // Under the video lock, so a newer list (say, after a role change) can't be overtaken by this.
    ctx.video.announce_to(&ctx, Some(&uid));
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
    drop(gate);
    let via = if link.is_web() { "browser" } else { "app" };
    tracing::info!(%remote, %uid, session, "{nickname} connected from the {via} (security level {level}, protocol v{version})");

    // Browsers keep everything on the control stream (see `web::transport`).
    let bulk = link.native().filter(|_| version >= fireside_proto::bulk::SINCE);
    let one_stream = bulk.is_none();
    // Writer: drains the outbound queue into the control stream. It ends with the connection, and
    // the queue with it, which tells whoever is waiting to add to the queue (see `Client::pace`).
    let mut writer = tokio::spawn({
        let (link, ctx) = (link.clone(), ctx.clone());
        async move {
            loop {
                let msg = tokio::select! {
                    msg = rx.recv() => match msg {
                        Some(msg) => msg,
                        None => break,
                    },
                    () = link.closed() => break,
                };
                let Some(msg) = for_reader(msg, version, session, &ctx) else { continue };
                let written = if one_stream && Stored::answers(&msg) {
                    write_frame(&mut Sparing::new(&link, &mut send), &msg).await
                } else {
                    write_frame(&mut send, &msg).await
                };
                if written.is_err() {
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
                let Some((_, payload)) = voice::decode_outgoing(&packet) else { continue };
                if stream_sound::is_sound(payload) {
                    ctx.video.relay_sound(&ctx, session, &packet);
                    continue;
                }
                if payload.len() > voice::MAX_OPUS_PAYLOAD {
                    continue;
                }
                let peers = ctx.hub.voice_peers(session, |u| ctx.may_speak(u));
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

    // Screen share frames: one unidirectional stream each. Browsers can watch but not share, so
    // nothing comes from them.
    let video_task = link.native().map(|conn| tokio::spawn(crate::video::receive(conn.clone(), session, ctx.clone())));

    let mut client = Client::new(session, uid.clone(), tx.clone(), ctx.clone());
    client.public_key = public_key;
    client.version = version;
    if let (Some(hash), false) = (avatar, avatar_known) {
        let msg = ClientMsg::SetProfile { nickname: nickname.clone(), avatar: Some(hash), profile };
        client.await_image(hash, msg);
    }
    let result = client.run(&mut recv, bulk).await;
    if tx.has_overflowed() {
        // It stopped reading while messages for it kept coming: cut off rather than queued for
        // without end, as the IRC gateway cuts off a client past its SendQ.
        tracing::warn!(%uid, session, "{nickname} wasn't reading and its queue filled up: disconnecting it");
        link.close(b"too far behind");
    }
    let database_failed = result.as_ref().is_err_and(crate::db::failed);
    if database_failed {
        let message = "the server's database had a problem, so it disconnected you".into();
        let _ = tx.send(ServerMsg::Error { message });
    }

    voice_task.abort();
    if let Some(video_task) = video_task {
        video_task.abort();
    }
    drop(client);
    drop(tx);
    drop(registered);
    if database_failed {
        // Give the reason time to arrive before the connection drops.
        let told = async {
            let _ = (&mut writer).await;
            link.closed().await;
        };
        let _ = timeout(Duration::from_secs(2), told).await;
    }
    writer.abort();
    // So the member list's last_seen is when they left. Best effort: the session is over anyway.
    if let Err(e) = ctx.db.touch_user(&uid).await {
        tracing::warn!(%uid, "couldn't record last seen: {e:#}");
    }
    tracing::info!(%uid, session, "{nickname} disconnected");
    result
}

/// A session in the hub. Dropping it takes the session out, so nobody is left online however their
/// connection ends, even by an error before they were welcomed.
struct Registered {
    ctx: Arc<Ctx>,
    session: SessionId,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.ctx.video.moved(&self.ctx, self.session, None);
        // Tells whoever could see it.
        self.ctx.hub.remove(self.session);
    }
}

/// A connected, authenticated client. The IRC gateway drives one too, so both front ends share
/// the same checks, storage and broadcasts.
pub(crate) struct Client {
    session: SessionId,
    uid: String,
    tx: Sender,
    ctx: Arc<Ctx>,
    /// Messages parked until the client uploads the image they refer to.
    awaiting: VecDeque<(ImageHash, ClientMsg)>,
    /// What became of the admin action being handled, for its log line.
    admin_log: AdminLog,
    public_key: [u8; 32],
    /// The client's protocol version.
    version: u32,
    /// Paces the requests with big answers (see [`Client::pace`]).
    throttle: Throttle,
    /// When the last typing notice was passed on.
    last_typing: Option<std::time::Instant>,
    /// Ids of text messages this session posted or edited, for the IRC gateway to tell its own
    /// echoes from the same identity's messages sent from another device. Drained with
    /// [`Client::take_sent_texts`].
    sent_texts: Vec<i64>,
    /// When this session last played a sound, for [`sound::PLAY_COOLDOWN_MS`].
    last_sound: Option<std::time::Instant>,
    reaction_limiter: crate::reactions::Limiter,
    uploads: crate::attachments::Uploads,
}

impl Client {
    pub(crate) fn new(session: SessionId, uid: String, tx: Sender, ctx: Arc<Ctx>) -> Self {
        // The handshake sets `public_key` and `version`; IRC sessions can't send DMs, so never need
        // the key.
        Self {
            session,
            uid,
            tx,
            ctx,
            awaiting: VecDeque::new(),
            admin_log: AdminLog::default(),
            public_key: [0; 32],
            version: PROTOCOL_VERSION,
            throttle: Throttle::new(std::time::Instant::now()),
            last_typing: None,
            sent_texts: Vec::new(),
            last_sound: None,
            reaction_limiter: Default::default(),
            uploads: Default::default(),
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

    /// Serves the client's requests until it leaves, or until it's so far behind on reading
    /// that its queue overflowed (the caller disconnects it).
    ///
    /// `bulk` is the connection, if files and pictures get streams of their own on it (see
    /// [`fireside_proto::bulk`]).
    async fn run(
        &mut self,
        recv: &mut (impl AsyncRead + Unpin),
        bulk: Option<&quinn::Connection>,
    ) -> anyhow::Result<()> {
        // Fetches of pictures and sound clips are answered off to one side (see `send_stored`).
        let (stored, fetches) = mpsc::channel(MAX_WAITING);
        let answered = send_stored(self.ctx.clone(), self.session, self.tx.clone(), bulk, fetches);
        let (upload, uploads) = mpsc::channel(1);
        let uploading = async {
            if let Some(conn) = bulk {
                crate::bulk::receive(conn, upload).await;
            }
            std::future::pending().await
        };
        tokio::select! {
            biased;
            ended = self.serve(recv, uploads, &stored) => ended,
            // Never first: it has no end while `stored` is here to ask it for more.
            () = answered => Ok(()),
            ended = uploading => ended,
        }
    }

    async fn serve(
        &mut self,
        recv: &mut (impl AsyncRead + Unpin),
        mut uploads: mpsc::Receiver<Result<ClientMsg, FrameError>>,
        stored: &mpsc::Sender<(Stored, Instant)>,
    ) -> anyhow::Result<()> {
        // Kept while something else is dealt with: a read dropped midway loses its place.
        async fn next<R: AsyncRead + Unpin>(recv: &mut R) -> (Result<ClientMsg, FrameError>, &mut R) {
            (read_frame(recv).await, recv)
        }
        let mut control = std::pin::pin!(next(recv));
        let outbox = self.tx.clone();
        loop {
            // Watched while waiting for a request: a client that sends nothing and reads nothing
            // is filled up by everyone else's messages. A request already being handled is
            // finished first, so nothing is left half done.
            let read = tokio::select! {
                biased;
                () = outbox.overflowed() => bail!("outbound queue overflowed"),
                (read, recv) = &mut control => {
                    control.set(next(recv));
                    read
                }
                Some(read) = uploads.recv() => read,
            };
            let msg = match read {
                Ok(msg) => msg,
                Err(FrameError::Closed) => return Ok(()),
                // Most likely a request from a newer client. Say so rather than leave it waiting.
                Err(FrameError::Unknown(why)) => {
                    tracing::debug!(session = self.session, "skipped an unknown message: {why}");
                    self.send(ServerMsg::Error {
                        message: "this server doesn't understand that yet (it may be older than your client)".into(),
                    });
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if let Some(fetch) = Stored::of(&msg) {
                // Only a flood waits here: for room among the fetches already waiting.
                let now = Instant::now();
                let turn = now + self.throttle.take(fetch.kind(), now);
                tokio::select! {
                    // They may be waiting for the client to read, which it mightn't ever.
                    () = outbox.overflowed() => {}
                    _ = stored.send((fetch, turn)) => {}
                }
                continue;
            }
            self.pace(&msg).await?;
            // An upload can release parked messages, which are handled in order after it.
            let mut queue = VecDeque::from([msg]);
            while let Some(msg) = queue.pop_front() {
                self.handle(msg, &mut queue).await?;
            }
        }
    }

    /// Holds a request with a big answer back until this connection may have it: until its turn
    /// in what [`Throttle`] allows, and until the client has read most of what it was sent
    /// already. Requests are read one at a time, so the rest of a flood waits behind it unread.
    async fn pace(&mut self, msg: &ClientMsg) -> anyhow::Result<()> {
        let Some(kind) = Costly::of(msg) else { return Ok(()) };
        let wait = self.throttle.take(kind, Instant::now());
        if !wait.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                // What a connection sent before it closed is still read: without this, a flood
                // left behind would keep its session here for as long as its turns take.
                () = self.tx.closed() => bail!("connection closed"),
            }
        }
        self.tx.caught_up().await;
        Ok(())
    }

    fn send(&self, msg: ServerMsg) {
        let _ = self.tx.send(msg);
    }

    fn error(&self, message: impl Into<String>) {
        let message = message.into();
        // Kept for the log line, in case it's an admin action being refused (see `admin`).
        *self.admin_log.refused.lock().unwrap() = Some(message.clone());
        self.send(ServerMsg::Error { message });
    }

    /// Gives up on a message that was waiting for an upload. Someone is waiting to hear how a
    /// change to webhooks or apps went, and that one to a role is over.
    fn give_up(&self, msg: ClientMsg, why: &str) {
        match msg {
            ClientMsg::Admin(AdminAction::Integration { id, .. }) => {
                self.send(ServerMsg::IntegrationDone { id, error: Some(why.to_owned()), secret: None })
            }
            ClientMsg::Admin(AdminAction::UpdateRole { role, .. }) => self.send(ServerMsg::RoleUpdateDone { role }),
            _ => {}
        }
    }

    /// Answers a message from someone who's timed out, in the way whoever sent it is waiting for.
    fn not_now(&self, msg: ClientMsg, why: String) {
        match msg {
            // The app sends these by itself.
            ClientMsg::Typing { .. } => {}
            ClientMsg::RunCommand { id, .. } => {
                self.send(ServerMsg::CommandDone { id, posted: false, error: Some(why) })
            }
            ClientMsg::StartVideo { stream, .. } => self.send(ServerMsg::VideoStopped { stream, reason: why }),
            _ => self.error(why),
        }
    }

    fn me(&self) -> Option<UserInfo> {
        self.ctx.hub.user(self.session)
    }

    fn update_me(&self, change: impl FnOnce(&mut UserInfo)) {
        if let Some(info) = self.ctx.hub.update(self.session, change) {
            self.ctx.video.moved(&self.ctx, self.session, info.voice_channel);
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
    /// so the database and the hub agree on which came last. Nothing changes for someone who was
    /// just kicked or banned, which that lock is held for too.
    pub(crate) async fn set_presence_with(
        &self,
        choose: impl FnOnce(Presence) -> Presence,
    ) -> anyhow::Result<Presence> {
        let _guard = self.ctx.role_lock.lock().await;
        let current = self.ctx.db.presence(&self.uid).await?;
        let wanted = choose(current);
        if wanted != current && self.me().is_some() {
            self.ctx.db.set_presence(&self.uid, wanted).await?;
            self.update_identity(|u| u.presence = wanted);
        }
        Ok(current)
    }

    /// Joins a voice channel, taking this identity's other devices out of voice first. The hub
    /// tells everyone, in order.
    fn join_voice(&self, channel: ChannelId) {
        let ctx = &self.ctx;
        // Checked again under the hub lock, with the roles and overrides as they are then: a
        // change reloads them before evicting under the same lock, so one of the two always sees
        // the other.
        let need = Permissions::VIEW_CHANNELS | Permissions::CONNECT_VOICE;
        let change = ctx
            .hub
            .join_voice_if(self.session, channel, |u| ctx.channel_permissions(u, channel).is_some_and(|p| p.has(need)));
        for info in change.moved {
            ctx.video.moved(ctx, info.session, None);
        }
        if change.joined.is_some() {
            ctx.video.moved(ctx, self.session, Some(channel));
        }
    }

    /// Parks `msg` until the client uploads `hash`, and asks for it.
    fn await_image(&mut self, hash: ImageHash, msg: ClientMsg) {
        if self.awaiting.len() >= MAX_AWAITING
            && let Some((_, msg)) = self.awaiting.pop_front()
        {
            let why = "too much else is waiting for pictures";
            if matches!(msg, ClientMsg::Admin(AdminAction::UpdateRole { .. })) {
                self.send(ServerMsg::Error { message: why.into() });
            }
            self.give_up(msg, why);
        }
        self.admin_log.parked = true;
        self.awaiting.push_back((hash, msg));
        self.send(ServerMsg::NeedImage { hash });
    }

    /// Drops a parked change to `role`, whose picture may still come.
    fn forget_role_update(&mut self, role: RoleId) {
        self.awaiting
            .retain(|(_, m)| !matches!(m, ClientMsg::Admin(AdminAction::UpdateRole { role: r, .. }) if *r == role));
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
        // Kicked or banned, with the connection about to close (see `crate::bans`).
        if self.me().is_none() {
            return Ok(());
        }
        // Held until it's done, so a timeout doesn't start in between (see `crate::timeouts`).
        let _gate = match while_timed_out(&msg) {
            Meanwhile::May | Meanwhile::Decided => None,
            Meanwhile::MayNot => {
                let gate = ctx.timeouts.gate(&self.uid).await;
                if let Some(why) = ctx.timeouts.refusal(&self.uid) {
                    self.not_now(msg, why);
                    return Ok(());
                }
                Some(gate)
            }
        };
        match msg {
            ClientMsg::Hello { .. } | ClientMsg::Challenge => self.error("already authenticated"),
            ClientMsg::JoinVoice { channel } => match self.channel_access(channel) {
                Some((c, _)) if c.kind != ChannelKind::Voice => self.error("not a voice channel"),
                None => self.error("not a voice channel"),
                Some((c, perms)) => {
                    if self.need_in(&c, perms, Permissions::CONNECT_VOICE) {
                        self.join_voice(channel);
                    }
                }
            },
            ClientMsg::LeaveVoice => self.update_me(|u| u.voice_channel = None),
            ClientMsg::SendText { channel, body, pings, role_pings, reply_to, attachments } => {
                // A channel you can't see is as good as missing.
                let Some((c, perms)) = self.channel_for(channel, Permissions::SEND_MESSAGES, "no such channel") else {
                    return Ok(());
                };
                if !attachments.is_empty() && !self.need_in(&c, perms, Permissions::ATTACH_FILES) {
                    return Ok(());
                }
                // Links to channels go in by id. What's stored is what has to fit, and what's looked
                // through for pings: a channel's name pings nobody.
                let body = self.link_channels(body.trim());
                let body = body.as_str();
                if (body.is_empty() && attachments.is_empty()) || body.len() > MAX_TEXT_LEN {
                    self.error("message is empty or too long");
                } else if attachments.len() > attachment::MAX_PER_MESSAGE {
                    self.error(format!("a message can have at most {} files", attachment::MAX_PER_MESSAGE));
                } else if !ctx.db.attachments_ready(&attachments, &self.uid, channel).await? {
                    // Before it counts as a post for slow mode.
                    self.error(crate::attachments::FILES_MISSING);
                } else if !self.text_allowed(channel, perms.has(Permissions::BYPASS_SLOW_MODE)).await? {
                    // Refused with the wait; nothing stored.
                } else if let Some(me) = self.me() {
                    // A reply to a message that's gone (or was never here) is sent as a plain one.
                    let reply = match reply_to {
                        Some(to) => ctx.db.original(channel, to).await?.map(|o| Reply { to, original: Some(o) }),
                        None => None,
                    };
                    // A reply may ping the person it answers without naming them.
                    let answered =
                        reply.as_ref().and_then(|r| r.original.as_ref()).map(|o| o.author_uid.clone()).filter(|uid| {
                            *uid != self.uid && pings.contains(uid) && integration::author_kind(uid).is_none()
                        });
                    let mut pings = self.checked(body, pings, role_pings).await?;
                    if let Some(uid) = answered
                        && !pings.people.contains(&uid)
                        && pings.people.len() < MAX_PINGS
                    {
                        pings.people.push(uid);
                    }
                    pings.here = crate::reads::here(&ctx, channel, &self.uid, pings.mass);
                    let words = ctx.held_for(me.permissions(&ctx.roles()), body);
                    // The server's emoji go in by id, so renaming one doesn't lose it from here.
                    let body = emoji::tag(body, &ctx.config().custom_emoji());
                    let author = (self.uid.as_str(), me.nickname.as_str());
                    if !words.is_empty() {
                        let (uid, nickname) = author;
                        let (body, reply_to) = (body.as_str(), reply.map(|r| r.to));
                        let (files, words) = (attachments.as_slice(), words.as_slice());
                        let new = automod::New {
                            channel,
                            uid,
                            nickname,
                            body,
                            pings,
                            reply_to,
                            files,
                            words,
                            scheduled: None,
                        };
                        match ctx.hold(new).await? {
                            // Approved, it comes back as one of ours.
                            Ok(id) => {
                                self.sent_text(id);
                                if self.version < fireside_proto::automod::SINCE {
                                    self.error(automod::HELD);
                                }
                            }
                            Err(why) => self.error(why),
                        }
                        return Ok(());
                    }
                    match ctx.db.insert_message_with(channel, author, &body, pings, reply, &attachments).await? {
                        Some(message) => {
                            self.sent_text(message.id);
                            ctx.broadcast_in(channel, &ServerMsg::Text(message));
                        }
                        None => self.error(crate::attachments::FILES_MISSING),
                    }
                }
            }
            ClientMsg::FetchHistory { channel } => {
                // Nothing for a channel you can't see; you've been sent a list without it.
                if self.channel_access(channel).is_some() {
                    let mut messages = ctx.db.history(channel).await?;
                    self.add_reactions(channel, &mut messages).await?;
                    // Checked again: access may have gone while reading.
                    if self.channel_access(channel).is_some() {
                        self.send(ServerMsg::History { channel, messages });
                    }
                }
            }
            ClientMsg::FetchHistoryBefore { channel, before } => {
                // As FetchHistory: nothing for a channel you can't see, checked again after reading.
                if self.channel_access(channel).is_some() {
                    let mut messages = ctx.db.history_page(channel, before).await?;
                    let start = (messages.len() as i64) < crate::db::HISTORY_LIMIT;
                    self.add_reactions(channel, &mut messages).await?;
                    if self.channel_access(channel).is_some() {
                        self.send(ServerMsg::HistoryBefore { channel, before, messages, start });
                    }
                }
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
                // Takes the place of one still waiting for its picture, which would undo it.
                self.awaiting.retain(|(_, m)| !matches!(m, ClientMsg::SetProfile { .. }));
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
                        self.error(why);
                        for (_, msg) in std::mem::take(&mut self.awaiting) {
                            self.give_up(msg, why);
                        }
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
            ClientMsg::FetchImage { hash } => self.send(Stored::Image(hash).answer(&ctx, self.session).await?),
            ClientMsg::StartUpload { id, target, name, media_type, size, preview_of } => {
                if let Some(me) = self.me() {
                    let offer = crate::attachments::Offer { id, target, name, media_type, size, preview_of };
                    let answer = self.uploads.start(&ctx, &me, offer).await?;
                    self.send(answer);
                }
            }
            ClientMsg::UploadChunk { id, data } => {
                if let Some(me) = self.me()
                    && let Some(answer) = self.uploads.chunk(&ctx, &me, id, &data).await?
                {
                    self.send(answer);
                }
            }
            ClientMsg::CancelUpload { id } => self.uploads.cancel(&ctx, &self.uid, id).await?,
            ClientMsg::FetchAttachment { id, offset } => {
                self.send(Stored::File(id, offset).answer(&ctx, self.session).await?)
            }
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
                if let Err(e) = ctx.video.start(&ctx, (self.session, stream), request, &limits) {
                    self.send(ServerMsg::VideoStopped { stream, reason: e.to_string() });
                }
            }
            ClientMsg::StopVideo { stream } => ctx.video.stop(&ctx, (self.session, stream), None),
            ClientMsg::WatchVideo { session, stream, sound, av1 } => {
                if let Err(e) = ctx.video.watch(&ctx, self.session, (session, stream), sound, av1) {
                    self.error(e.to_string());
                }
            }
            ClientMsg::UnwatchVideo { session, stream } => ctx.video.unwatch(&ctx, self.session, (session, stream)),
            ClientMsg::RequestKeyframe { session, stream } => {
                ctx.video.viewer_wants_keyframe(&ctx.hub, self.session, (session, stream))
            }
            ClientMsg::Admin(ref action) => self.admin(action.clone(), &msg).await?,
            ClientMsg::FetchIntegrations => {
                if self.require(Permissions::MANAGE_WEBHOOKS) {
                    self.send_integrations().await?;
                }
            }
            ClientMsg::RunCommand { id, channel, app, command, arguments } => {
                let session = self.session;
                let run = crate::integrations::Run { id, session, channel, app, command, arguments };
                crate::integrations::start(&ctx, self.tx.clone(), run).await;
            }
            ClientMsg::StartSignIn => match &ctx.sign_in {
                Some(sign_in) => self.send(ServerMsg::SignInStarted { url: sign_in.start(&self.uid) }),
                None => self.send(ServerMsg::SignInFailed { message: sign_in::NOT_OFFERED.into() }),
            },
            ClientMsg::FinishSignIn(ref code) => {
                if let Some(answer) = ctx.finish_sign_in(self.session, &self.uid, code).await? {
                    self.send(answer);
                }
            }
            ClientMsg::StoreBackup { ref backup } => {
                if let Some(message) = ctx.store_backup(&self.uid, backup).await? {
                    self.send(ServerMsg::BackupRefused { message });
                }
            }
            ClientMsg::SignOut => {
                // Also if it ended by itself a moment ago: the app is waiting to hear.
                let url = ctx.sign_out(&self.uid).await?.unwrap_or_default();
                self.send(ServerMsg::SignedOut { url });
                if ctx.sign_in_needed(&self.uid).await?.is_some() {
                    ctx.send_to_sign_in(&self.uid);
                }
            }
            ClientMsg::FetchBans { after } => {
                // Bans change under this lock, so none can be told of before a page read earlier.
                let _guard = ctx.role_lock.lock().await;
                if self.require(Permissions::BAN_MEMBERS) {
                    let bans = ctx.db.bans(after.as_deref(), BANS_PAGE).await?;
                    let next = bans.get(BANS_PAGE - 1).map(|b| b.uid.clone());
                    self.send(ServerMsg::Bans { after, bans, next });
                }
            }
            ClientMsg::FetchAuditLog { before, filter } => {
                // Roles change and people are removed under this lock, so nobody gets a page they
                // just lost the right to. Anything logged after it's read, they're told of.
                let _guard = ctx.role_lock.lock().await;
                if self.require(Permissions::VIEW_AUDIT_LOG) {
                    let (entries, next) = ctx.db.audit_page(before, filter).await?;
                    self.send(ServerMsg::AuditLog { before, filter, entries, next });
                }
            }
            ClientMsg::FetchHeld => ctx.send_held(self.session).await?,
            ClientMsg::ReviewHeld { message, approve } => {
                if let Err(why) = ctx.review_held(self.session, message, approve).await? {
                    self.error(why);
                    // They were shown something that's out of date.
                    ctx.send_held(self.session).await?;
                }
            }
            ClientMsg::FetchAutomodWords => {
                // As FetchAuditLog, and the list only changes under this lock.
                let _guard = ctx.role_lock.lock().await;
                if self.require(Permissions::EDIT_SERVER) {
                    self.send(ServerMsg::AutomodWords(ctx.automod_list()));
                }
            }
            ClientMsg::FetchTimeouts { after } => {
                // As with bans.
                let _guard = ctx.role_lock.lock().await;
                if self.require(Permissions::TIMEOUT_MEMBERS) {
                    let timeouts = ctx.db.timeouts(after.as_deref(), TIMEOUTS_PAGE).await?;
                    let next = timeouts.get(TIMEOUTS_PAGE - 1).map(|t| t.uid.clone());
                    self.send(ServerMsg::Timeouts { after, timeouts, next });
                }
            }
            ClientMsg::FetchMembers => {
                // Anyone may list members (the sidebar shows who's offline); how each joined is
                // for those who manage roles, since it names privilege keys.
                let roles = ctx.roles();
                let manager = self.me().is_some_and(|u| u.hierarchy(&roles).perms.has(Permissions::ASSIGN_ROLES));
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
                if !manager {
                    for m in &mut members {
                        m.joined_via = JoinMethod::Unknown;
                    }
                }
                self.send(ServerMsg::Members(members));
            }
            ClientMsg::DeleteMessage { channel, message } => {
                let visible = self.channel_access(channel).is_some();
                let Some(author) = ctx.db.message_author(channel, message).await?.filter(|_| visible) else {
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
                    ctx.attachments.sweep_soon();
                    ctx.broadcast_in(channel, &ServerMsg::MessageDeleted { channel, message });
                }
            }
            ClientMsg::ScheduleText { channel, body, pings, role_pings, send_at } => {
                use fireside_proto::scheduled::{MAX_SCHEDULED, check_time};
                // As SendText; checked again when it's posted.
                if self.channel_for(channel, Permissions::SEND_MESSAGES, "no such channel").is_none() {
                    return Ok(());
                }
                let body = self.link_channels(body.trim());
                let body = body.as_str();
                let send_at = check_time(send_at, crate::db::now());
                let refusal = if body.is_empty() || body.len() > MAX_TEXT_LEN {
                    Some("message is empty or too long".to_owned())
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
                if self.channel_for(channel, Permissions::SEND_MESSAGES, "no such message").is_none() {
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
                // A client that can't show files edits a text that names them.
                let names = crate::attachments::names(&current.attachments);
                let typed = attachment::strip_stand_in(body.trim(), names).trim();
                // One that can't show links to channels edits a text with their names.
                let typed = if self.version < channel_link::SINCE {
                    crate::channel_links::retag(typed, &current.body, &self.visible_channels())
                } else {
                    typed.to_owned()
                };
                let body = self.link_channels(&typed);
                let body = body.as_str();
                if (body.is_empty() && current.attachments.is_empty()) || body.len() > MAX_TEXT_LEN {
                    self.error("message is empty or too long");
                    return Ok(());
                }
                // The server's emoji go in by id, as when it was sent. The same text is no change,
                // even with an emoji named as it's called now rather than as it was then.
                let list = ctx.config().custom_emoji();
                let tagged = emoji::tag(body, &list);
                let same = |text: &str| emoji::untag(&current.body, &list) == emoji::untag(text, &list);
                // Nor is it one if a name in it has become a channel's since.
                if same(&tagged) || same(&emoji::tag(&typed, &list)) {
                    return Ok(());
                }
                // It had none, or a moderator has seen the ones it had.
                if let Some(me) = self.me() {
                    let perms = me.permissions(&ctx.roles());
                    let before = ctx.held_for(perms, &current.body);
                    if ctx.held_for(perms, body).iter().any(|w| !before.contains(w)) {
                        self.error(automod::NOT_IN_AN_EDIT);
                        return Ok(());
                    }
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
                    ctx.broadcast_in(channel, &ServerMsg::MessageEdited(edited));
                }
            }
            ClientMsg::SetPinned { channel, message, pinned } => {
                // A channel you can't see is as good as missing, and so are its messages.
                let Some((c, _)) = self.channel_for(channel, Permissions::PIN_MESSAGES, "no such message") else {
                    return Ok(());
                };
                let Some(current) = ctx.db.message(channel, message).await? else {
                    self.error("no such message");
                    return Ok(());
                };
                if current.pinned.is_some() == pinned {
                    return Ok(());
                }
                let by = pinned.then(|| self.me().map(|me| me.nickname)).flatten();
                let by = by.as_deref().map(|nickname| (self.uid.as_str(), nickname));
                if pinned && by.is_none() {
                    return Ok(());
                }
                match ctx.db.set_pinned(channel, message, by).await? {
                    Some(changed) => {
                        let verb = if pinned { "pinned" } else { "unpinned" };
                        tracing::info!(uid = %self.uid, channel, message, "{verb} a message");
                        ctx.broadcast_in(channel, &ServerMsg::PinChanged(changed));
                    }
                    // Someone else got there first, or the channel is full.
                    None if pinned && ctx.db.pin_count(channel).await? >= MAX_PINS => {
                        self.error(format!("#{} already has {MAX_PINS} pinned messages; unpin one first", c.name))
                    }
                    None => {}
                }
            }
            ClientMsg::FetchPins { channel } => {
                // As FetchHistory: nothing for a channel you can't see, checked again after reading.
                if self.channel_access(channel).is_some() {
                    let messages = ctx.db.pins(channel).await?;
                    if self.channel_access(channel).is_some() {
                        self.send(ServerMsg::Pins { channel, messages });
                    }
                }
            }
            ClientMsg::SearchMessages { id, query, before } => {
                self.send(crate::search::answer(&ctx, self.session, id, query, before).await)
            }
            ClientMsg::FetchHistoryAround { channel, message } => {
                // As FetchHistory, but answered either way: whoever followed a link is waiting to
                // hear. A channel you can't see is as empty as one that isn't there.
                let (mut messages, mut start, mut end) = (Vec::new(), true, true);
                if self.channel_access(channel).is_some() {
                    (messages, start, end) = ctx.db.history_around(channel, message).await?;
                    self.add_reactions(channel, &mut messages).await?;
                    if self.channel_access(channel).is_none() {
                        (messages, start, end) = (Vec::new(), true, true);
                    }
                }
                self.send(ServerMsg::HistoryAround { channel, message, messages, start, end });
            }
            ClientMsg::React { channel, message, emoji, add } => self.react(channel, message, &emoji, add).await?,
            ClientMsg::FetchReadState => crate::reads::answer(&ctx, self.session).await?,
            ClientMsg::MarkRead { channels } => crate::reads::mark(&ctx, self.session, channels).await?,
            ClientMsg::FetchMentions { id, before, unread_only } => {
                crate::reads::mentions(&ctx, self.session, id, before, unread_only).await?
            }
            ClientMsg::SendDm { to, sealed, attachments } => {
                let sender = (self.uid.as_str(), self.public_key);
                crate::dm::send(&ctx, sender, &self.tx, to, sealed, &attachments).await?;
            }
            ClientMsg::AckDms { ids } => {
                ctx.db.ack_dms(&self.uid, &ids).await?;
            }
            ClientMsg::Typing { channel } => {
                let now = std::time::Instant::now();
                if self.last_typing.is_some_and(|at| now.duration_since(at) < TYPING_MIN_GAP) {
                    return Ok(());
                }
                let may_post =
                    self.channel_access(channel).is_some_and(|(_, perms)| perms.has(Permissions::SEND_MESSAGES));
                if may_post {
                    self.last_typing = Some(now);
                    // Not to those who can't see us (an invisible session stays out of sight) or
                    // the channel.
                    let typing = ServerMsg::Typing { channel, session: self.session };
                    ctx.hub.broadcast_about_if(self.session, &typing, |u| ctx.can_view(u, channel));
                }
            }
            ClientMsg::SetPresence { presence } => {
                self.set_presence_with(|_| presence).await?;
            }
            ClientMsg::SetIdle { idle } => ctx.hub.set_idle(self.session, idle),
            ClientMsg::PlaySound { sound } => self.play_sound(sound),
            ClientMsg::SetEntrySound { sound } => {
                if sound.is_some_and(|id| !ctx.config().sounds.iter().any(|e| e.id == id)) {
                    self.error("no such sound");
                    return Ok(());
                }
                // Under `role_lock`, which registration holds while reading it, like the status.
                let _guard = ctx.role_lock.lock().await;
                if let Some(why) = ctx.timeouts.refusal(&self.uid) {
                    self.error(why);
                    return Ok(());
                }
                ctx.db.set_entry_sound(&self.uid, sound).await?;
                self.update_identity(|u| u.entry_sound = sound);
            }
            ClientMsg::FetchSound { hash } => self.send(Stored::Sound(hash).answer(&ctx, self.session).await?),
        }
        Ok(())
    }

    /// Plays a soundboard sound to everyone in this session's voice channel.
    fn play_sound(&mut self, sound: sound::SoundId) {
        let Some(me) = self.me() else { return };
        let Some(channel) = me.voice_channel else {
            self.error("join a voice channel to play sounds");
            return;
        };
        let Some((voice_channel, perms)) = self.channel_access(channel) else { return };
        if !self.need_in(&voice_channel, perms, Permissions::SPEAK) {
            return;
        }
        if me.voice.server_mute || me.voice.deafened() {
            self.error("you can't play sounds while deafened or muted by a moderator");
            return;
        }
        if !self.ctx.config().sounds.iter().any(|e| e.id == sound) {
            self.error("no such sound");
            return;
        }
        // Too soon after the last one: dropped quietly, as a double click would be.
        let now = std::time::Instant::now();
        let cooldown = Duration::from_millis(sound::PLAY_COOLDOWN_MS);
        if self.last_sound.is_some_and(|last| now.duration_since(last) < cooldown) {
            return;
        }
        self.last_sound = Some(now);
        self.ctx.hub.send_to_voice_channel(channel, &ServerMsg::SoundPlayed { session: self.session, sound });
    }

    /// Runs an admin action after checking the permission and rank it needs (see
    /// [`AdminAction`]), then logs what became of it. Only its [`admin_summary`] is logged, and
    /// only once the checks are done: anyone can send one, with a megabyte of text in it.
    async fn admin(&mut self, action: AdminAction, msg: &ClientMsg) -> anyhow::Result<()> {
        let what = admin_summary(&action);
        let saved = if let AdminAction::UpdateRole { role, .. } = action { Some(role) } else { None };
        self.admin_log.begin();
        let result = self.run_admin(action, msg).await;
        if let Some(role) = saved.filter(|_| !self.admin_log.parked) {
            self.send(ServerMsg::RoleUpdateDone { role });
        }
        if let Some(line) = self.admin_log.finish(&what, std::time::Instant::now()) {
            tracing::info!(uid = %self.uid, "{line}");
        }
        result
    }

    /// The action itself. Go through [`Self::admin`], which logs it.
    async fn run_admin(&mut self, action: AdminAction, msg: &ClientMsg) -> anyhow::Result<()> {
        let ctx = self.ctx.clone();
        // One at a time, also with sign-ins and timeouts: each one's checks see the roles, the ranks
        // and who's timed out as they are, and they stay that way until it's done.
        let _guard = ctx.role_lock.lock().await;
        ctx.sync_timeouts(crate::db::now()).await?;
        if let Some(why) = ctx.timeouts.refusal(&self.uid) {
            match action {
                AdminAction::Integration { .. } => {
                    self.give_up(msg.clone(), &why);
                    *self.admin_log.refused.lock().unwrap() = Some(why);
                }
                _ => self.error(why),
            }
            return Ok(());
        }
        // Changes to channels and categories hold this one too, so the audit log says what each
        // one really changed.
        let channel_change = matches!(
            action,
            AdminAction::CreateChannel { .. }
                | AdminAction::UpdateChannel { .. }
                | AdminAction::DeleteChannel { .. }
                | AdminAction::MoveChannel { .. }
                | AdminAction::SetChannelOverwrite { .. }
                | AdminAction::CreateCategory { .. }
                | AdminAction::RenameCategory { .. }
                | AdminAction::DeleteCategory { .. }
                | AdminAction::MoveCategory { .. }
        );
        let _channels = if channel_change { Some(ctx.audit_lock.lock().await) } else { None };
        let roles = ctx.roles();
        let Some(me) = self.me() else { return Ok(()) };
        let rank = me.hierarchy(&roles);
        let entry = |kind, target| crate::audit::entry(person(&me), kind, target);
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
                check!(self.may_require_level(min_security_level).await?);
                // As with SetProfile.
                self.awaiting.retain(|(_, m)| !matches!(m, ClientMsg::Admin(AdminAction::UpdateServer { .. })));
                check!(self.have_image(icon, msg).await?);
                let info = ctx.update_config(|c| {
                    c.name = name;
                    c.motd = motd;
                    c.icon = icon.as_ref().map(image::to_hex);
                    c.min_security_level = min_security_level;
                })?;
                ctx.hub.broadcast(&ServerMsg::ServerUpdated(info));
            }
            AdminAction::ChangeAutomodWords { add, remove } => {
                check!(self.need(&rank, Permissions::EDIT_SERVER));
                self.settle(ctx.change_automod_words(&me, add, remove).await?);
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
                check!(self.category_ok(category).await?);
                let id = ctx.db.create_channel(&name, kind, category).await?;
                let made = entry(AuditKind::ChannelCreated, subject(id, &name));
                ctx.log_action(AuditEntry { channel: Some(kind), ..made }).await;
                ctx.channels_changed(None).await?;
            }
            AdminAction::UpdateChannel { channel, name, voice, topic, slow_mode_secs } => {
                let Some(current) = ctx.db.channel(channel).await?.filter(|_| self.channel_access(channel).is_some())
                else {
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
                // It has no slow mode setting for voice channels, and sends what it last knew.
                let keeps_slow_mode = current.kind == ChannelKind::Voice && self.version < VOICE_CHAT_SINCE;
                let slow_mode_secs = if keeps_slow_mode { current.slow_mode_secs } else { slow_mode_secs };
                // As it will be stored.
                let slow_mode_secs = fireside_proto::slow_mode::clamp(slow_mode_secs);
                let new = Channel { name, voice: voice.clamped(), topic, slow_mode_secs, ..current.clone() };
                let edits = new.name != current.name
                    || new.voice != current.voice
                    || new.slow_mode_secs != current.slow_mode_secs;
                let retopics = new.topic != current.topic;
                check!(!edits || self.need(&rank, Permissions::EDIT_CHANNELS));
                check!(!retopics || self.need(&rank, Permissions::SET_TOPICS));
                if !edits && !retopics {
                    return Ok(());
                }
                if ctx.db.update_channel(channel, &new.name, new.voice, &new.topic, new.slow_mode_secs).await? {
                    let changes = crate::audit::channel_changes(&current, &new);
                    let updated = entry(AuditKind::ChannelUpdated, subject(channel, &current.name));
                    ctx.log_action(AuditEntry { channel: Some(current.kind), changes, ..updated }).await;
                    ctx.channels_changed(None).await?;
                } else {
                    self.error("no such channel");
                }
            }
            AdminAction::DeleteChannel { channel } => {
                check!(self.need(&rank, Permissions::DELETE_CHANNELS));
                let channels = ctx.db.channels().await?;
                let Some(target) =
                    channels.iter().find(|c| c.id == channel).filter(|_| self.channel_access(channel).is_some())
                else {
                    self.error("no such channel");
                    return Ok(());
                };
                // A voice channel's chat doesn't stand in for one: IRC and older apps don't have it.
                if target.kind == ChannelKind::Text
                    && channels.iter().filter(|c| c.kind == ChannelKind::Text).count() == 1
                {
                    self.error("a server needs at least one text channel");
                    return Ok(());
                }
                ctx.delete_channel(channel).await?;
                let deleted = entry(AuditKind::ChannelDeleted, subject(channel, &target.name));
                ctx.log_action(AuditEntry { channel: Some(target.kind), ..deleted }).await;
            }
            // Server mute and deafen are the person's, so another device doesn't get around them,
            // and they're stored, so neither does connecting again or a restart.
            AdminAction::SetUserVoice { session, server_mute, server_deaf } => {
                let Some(target) = ctx.hub.user(session) else {
                    self.error("that user has left");
                    return Ok(());
                };
                let (muted, deafened) = ctx.hub.server_voice(&target.uid);
                // Clients show someone who's timed out as muted, whether or not they are apart from
                // that, so asking for it changes nothing then.
                let timed_out = ctx.timeouts.is(&target.uid);
                let server_mute = if timed_out && server_mute { muted } else { server_mute };
                let mutes = muted != server_mute;
                let deafens = deafened != server_deaf;
                if !mutes && !deafens {
                    if timed_out && !server_mute {
                        self.error(format!("{} stays muted until their timeout ends", target.nickname));
                    }
                    return Ok(());
                }
                check!(!mutes || self.need(&rank, Permissions::MUTE_MEMBERS));
                check!(!deafens || self.need(&rank, Permissions::DEAFEN_MEMBERS));
                check!(self.outranks_member(&rank, &target.nickname, &target.hierarchy(&roles)));
                // Stored first: if that fails, nothing has changed.
                ctx.db.set_server_voice(&target.uid, server_mute, server_deaf).await?;
                ctx.hub.set_server_voice(&target.uid, server_mute, server_deaf);
            }
            AdminAction::Kick { session, reason } => self.remove_session(session, &reason, false).await?,
            AdminAction::Ban { session, reason } => self.remove_session(session, &reason, true).await?,
            AdminAction::BanMember { uid, reason } => {
                self.settle(ctx.remove_member(self.session, &uid, &reason, true).await?)
            }
            AdminAction::Unban { uid } => {
                let lifted = ctx.lift_ban(self.session, &uid).await?;
                self.settle(lifted.and_then(|name| name.ok_or_else(|| "They aren't banned.".to_owned())));
            }
            AdminAction::TimeOut { uid, secs, reason } => {
                self.settle(ctx.time_out(self.session, &uid, secs, &reason).await?)
            }
            AdminAction::LiftTimeout { uid } => {
                let lifted = ctx.lift_timeout(self.session, &uid).await?;
                self.settle(lifted.and_then(|name| name.ok_or_else(|| "They aren't timed out any more.".to_owned())));
            }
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
                let id = ctx.db.create_category(&name).await?;
                ctx.log_action(entry(AuditKind::CategoryCreated, subject(id, &name))).await;
                self.broadcast_categories().await?;
            }
            AdminAction::RenameCategory { category, name } => {
                check!(self.need(&rank, Permissions::MANAGE_CATEGORIES));
                let Some(name) = clean_name(&name, MAX_CATEGORY_NAME_CHARS) else {
                    self.error("category name is empty or too long");
                    return Ok(());
                };
                let old = self.category_name(Some(category)).await?;
                if ctx.db.rename_category(category, &name).await? {
                    if let Some(change) = change(AuditField::Name, &old, &name) {
                        let renamed = entry(AuditKind::CategoryRenamed, subject(category, &old));
                        ctx.log_action(AuditEntry { changes: vec![change], ..renamed }).await;
                    }
                    self.broadcast_categories().await?;
                } else {
                    self.error("no such category");
                }
            }
            AdminAction::DeleteCategory { category } => {
                check!(self.need(&rank, Permissions::MANAGE_CATEGORIES));
                let name = self.category_name(Some(category)).await?;
                if ctx.db.delete_category(category).await? {
                    ctx.log_action(entry(AuditKind::CategoryDeleted, subject(category, &name))).await;
                    self.broadcast_categories().await?;
                    ctx.channels_changed(None).await?;
                } else {
                    self.error("no such category");
                }
            }
            AdminAction::MoveChannel { channel, category, index } => {
                check!(self.need(&rank, Permissions::ARRANGE_CHANNELS));
                let Some((c, _)) = self.channel_access(channel) else {
                    self.error("no such channel");
                    return Ok(());
                };
                check!(self.category_ok(category).await?);
                let index = self.index_among_all(channel, category, index as usize);
                // Two categories can have the same name, so whether it changed goes by their ids.
                let changes = if c.category == category {
                    Vec::new()
                } else {
                    let (old, new) = (self.category_name(c.category).await?, self.category_name(category).await?);
                    vec![AuditChange { field: AuditField::Category, permission: Permissions::NONE, old, new }]
                };
                let moving = ctx.db.move_channel(channel, category, index).await?;
                if moving == Moving::NotThere {
                    self.error("no such channel");
                    return Ok(());
                }
                if moving == Moving::Moved {
                    let moved = entry(AuditKind::ChannelMoved, subject(channel, &c.name));
                    ctx.log_action(AuditEntry { channel: Some(c.kind), changes, ..moved }).await;
                }
                ctx.channels_changed(None).await?;
            }
            AdminAction::MoveCategory { category, index } => {
                check!(self.need(&rank, Permissions::ARRANGE_CHANNELS));
                let name = self.category_name(Some(category)).await?;
                let moving = ctx.db.move_category(category, index as usize).await?;
                if moving == Moving::NotThere {
                    self.error("no such category");
                    return Ok(());
                }
                if moving == Moving::Moved {
                    ctx.log_action(entry(AuditKind::CategoryMoved, subject(category, &name))).await;
                }
                self.broadcast_categories().await?;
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
                    ctx.video.moved(&ctx, info.session, None);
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
                check!(self.have_image(Some(hash), msg).await?);
                if ctx.db.image(&hash).await?.is_none_or(|bytes| bytes.len() > emoji::MAX_EMOJI_BYTES) {
                    self.error("emoji images can be at most 256 KB");
                    return Ok(());
                }
                let info = ctx.update_config(|c| {
                    // A new image for one that's there keeps its id, so its messages show it.
                    let id = match c.emoji.get(&name) {
                        Some(e) => e.id,
                        None => c.new_emoji_id(),
                    };
                    c.emoji.insert(name, crate::config::Emoji { id, image: image::to_hex(&hash) });
                })?;
                ctx.hub.broadcast(&ServerMsg::ServerUpdated(info));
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
                    None => ctx.hub.broadcast(&ServerMsg::ServerUpdated(info)),
                }
            }
            AdminAction::DeleteEmoji { name } => {
                check!(self.need(&rank, Permissions::MANAGE_EMOJI));
                let name = name.trim().to_ascii_lowercase();
                if ctx.config().emoji.contains_key(&name) {
                    let info = ctx.update_config(|c| {
                        c.emoji.remove(&name);
                    })?;
                    let left: Vec<_> = info.emoji.iter().map(|e| e.id).collect();
                    ctx.hub.broadcast(&ServerMsg::ServerUpdated(info));
                    if ctx.db.drop_lost_role_icons(&left).await? {
                        self.roles_changed().await?;
                    }
                }
            }
            AdminAction::AddSound { name, clip } => {
                check!(self.need(&rank, Permissions::MANAGE_SOUNDBOARD));
                let Some(name) = sound::clean_name(&name) else {
                    self.error("sound names are 1 to 32 characters");
                    return Ok(());
                };
                let hash = match sound::validate(&clip) {
                    Ok(hash) => hash,
                    Err(why) => {
                        self.error(why);
                        return Ok(());
                    }
                };
                if ctx.config().sounds.len() >= sound::MAX_SOUNDS {
                    self.error("this server has the most sounds it can have");
                    return Ok(());
                }
                ctx.db.put_image(&hash, &clip).await?;
                let info = ctx.update_config(|c| {
                    let id = c.new_sound_id();
                    c.sounds.push(crate::config::SoundEntry { id, name, clip: image::to_hex(&hash) });
                })?;
                ctx.hub.broadcast(&ServerMsg::ServerUpdated(info));
            }
            AdminAction::RenameSound { sound: id, name } => {
                check!(self.need(&rank, Permissions::MANAGE_SOUNDBOARD));
                let Some(name) = sound::clean_name(&name) else {
                    self.error("sound names are 1 to 32 characters");
                    return Ok(());
                };
                let mut found = false;
                let info = ctx.update_config(|c| {
                    if let Some(e) = c.sounds.iter_mut().find(|e| e.id == id) {
                        e.name = name;
                        found = true;
                    }
                })?;
                if found {
                    ctx.hub.broadcast(&ServerMsg::ServerUpdated(info));
                } else {
                    self.error("no such sound");
                }
            }
            AdminAction::DeleteSound { sound: id } => {
                check!(self.need(&rank, Permissions::MANAGE_SOUNDBOARD));
                if ctx.config().sounds.iter().any(|e| e.id == id) {
                    // Entry sounds that name it stay put: clients play the chime for an id the
                    // server no longer lists, and ids aren't reused.
                    let info = ctx.update_config(|c| c.sounds.retain(|e| e.id != id))?;
                    ctx.hub.broadcast(&ServerMsg::ServerUpdated(info));
                }
            }
            AdminAction::Integration { id, action } => {
                // Without the permission `act` refuses it, by its id. Nothing is uploaded for it.
                let may = rank.perms.has(Permissions::MANAGE_WEBHOOKS);
                if may {
                    self.admin_log.permitted.store(true, std::sync::atomic::Ordering::Relaxed);
                    check!(self.have_image(crate::integrations::avatar(&action), msg).await?);
                }
                let (error, secret) = match crate::integrations::act(&ctx, self.session, action).await {
                    Ok(secret) => (None, secret),
                    Err(Refusal::Because(why)) => (Some(why), None),
                    Err(Refusal::Failed(e)) => return Err(e),
                };
                self.admin_log.refused.lock().unwrap().clone_from(&error);
                self.send(ServerMsg::IntegrationDone { id, error, secret });
                if may {
                    // Even if it was refused, in case what they were looking at is out of date.
                    self.send_integrations().await?;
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
                // Bits either side doesn't know mean nothing; don't store them.
                let permissions = permissions.intersection(self.known_permissions());
                check!(self.may_grant(&rank, permissions));
                let id = ctx.db.create_role(&name, color, permissions, hoist, mentionable).await?;
                tracing::info!(uid = %self.uid, role = id, "created role '{name}'");
                self.roles_changed().await?;
            }
            AdminAction::UpdateRole { role, name, color, permissions, hoist, mentionable, icon, color_end } => {
                let owner = ctx.is_owner(&self.uid).await?;
                let Some(old) = self.find_role(&roles, role) else { return Ok(()) };
                check!(self.may_edit_role(&rank, old, owner));
                // @everyone keeps all but its permissions.
                let (name, look, hoist, mentionable, icon) = if old.is_everyone() {
                    (old.name.clone(), old.name_color(), old.hoist, old.mentionable, old.icon)
                } else {
                    let Some(name) = clean_name(&name, MAX_ROLE_NAME_CHARS) else {
                        self.error("role name is empty or too long");
                        return Ok(());
                    };
                    // Nor does an older app know of a gradient. It was shown the first colour, and
                    // keeps the second by leaving that one alone.
                    let kept = self.version < role_color::SINCE && color == old.color;
                    let Some(look) = role_color::clean(color, if kept { old.color_end } else { color_end }) else {
                        let why =
                            if color.is_none() { "a gradient needs two colours" } else { "that isn't a valid colour" };
                        self.error(why);
                        return Ok(());
                    };
                    // An older app doesn't know of the icon, so leaving it out means nothing.
                    let icon = if self.version < role_icon::SINCE { old.icon } else { icon };
                    (name, look, hoist, mentionable, icon)
                };
                // Known bits come from the client; the role's others stay put.
                let known = self.known_permissions();
                let permissions = permissions.intersection(known) | old.permissions.difference(known);
                let added = permissions.difference(old.permissions);
                check!(rank.may_add_permissions(added, owner) || self.may_grant(&rank, added));
                let loses_admin = old.permissions.contains(Permissions::ADMINISTRATOR)
                    && !permissions.contains(Permissions::ADMINISTRATOR);
                check!(!loses_admin || self.keeps_an_admin(Without { role: Some(role), ..Default::default() }).await?);
                // As with SetProfile.
                self.forget_role_update(role);
                check!(icon == old.icon || self.role_icon_ok(icon, msg).await?);
                let new = Role {
                    id: role,
                    name,
                    color: look.map(NameColor::first),
                    permissions,
                    position: old.position,
                    hoist,
                    mentionable,
                    icon,
                    color_end: look.and_then(NameColor::end),
                };
                if ctx.db.update_role(&new).await? {
                    tracing::info!(uid = %self.uid, role, "updated role '{}'", new.name);
                    self.roles_changed().await?;
                    let flipped = Permissions(permissions.0 ^ old.permissions.0);
                    if flipped.has(Permissions::MANAGE_EMOJI) && !known.has(Permissions::MANAGE_SOUNDBOARD) {
                        // Their app calls it Manage emoji and sounds. Not a refusal, so not `error`.
                        let message = "The Manage emoji and sounds switch now changes only emoji management. Update \
                                       Fireside to change Manage soundboard separately.";
                        self.send(ServerMsg::Error { message: message.into() });
                    }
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
                    self.forget_role_update(role);
                    tracing::info!(uid = %self.uid, role, "deleted role '{}'", old.name);
                    // RolesUpdated tells clients to drop it from members too.
                    ctx.hub.strip_role(role);
                    // Its overrides went with it.
                    ctx.channels_changed(None).await?;
                    self.roles_changed().await?;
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
                // Out of a voice channel they may no longer be in right away, not after the
                // awaits below.
                ctx.enforce_voice();
                if stored || !live.is_empty() {
                    member.roles = ctx.db.member_roles(&uid).await?;
                    // Everyone hears this, so not for someone invisible.
                    if ctx.hub.seen_online(&uid) {
                        member.last_seen = crate::db::now();
                    }
                    ctx.announce_member(&member);
                }
                if !live.is_empty() {
                    // What they can see may have changed; this also takes them out of voice if
                    // they may no longer be there.
                    ctx.resend_channels(Some(&uid)).await;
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
                ctx.attachments.sweep_soon();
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
                    ctx.hub.broadcast(&ServerMsg::MembersRemoved { uids: removed });
                }
            }
            AdminAction::SetChannelOverwrite { channel, role, change, allow, deny } => {
                check!(self.need(&rank, Permissions::EDIT_CHANNELS));
                let Some((c, mine)) = self.channel_access(channel) else {
                    self.error("no such channel");
                    return Ok(());
                };
                let Some(role_info) = self.find_role(&roles, role) else { return Ok(()) };
                check!(self.outranks_role(&rank, role_info));
                let old = c
                    .overwrite(role)
                    .map_or(Overwrite { role, allow: Permissions::NONE, deny: Permissions::NONE }, Overwrite::clean);
                // Only the bits being changed; the rest stay as stored.
                let keep = Permissions::ALL.difference(change);
                let new = Overwrite {
                    role,
                    allow: old.allow.intersection(keep).union(allow.intersection(change)),
                    deny: old.deny.intersection(keep).union(deny.intersection(change)),
                }
                .clean();
                if new == old {
                    return Ok(());
                }
                // Like granting a role a permission: only ones you have, here.
                let changed = Permissions((new.allow.0 ^ old.allow.0) | (new.deny.0 ^ old.deny.0));
                if let Some(p) = changed.iter().find(|p| !mine.has(p.perm)) {
                    self.error(format!("you can't change {} here because you don't have it", p.label));
                    return Ok(());
                }
                let mut after = c.clone();
                after.overwrites.retain(|o| o.role != role);
                after.overwrites.push(new);
                if !me.channel_permissions(&roles, &after).has(Permissions::VIEW_CHANNELS) {
                    self.error(format!("that would hide #{} from you", c.name));
                    return Ok(());
                }
                if ctx.db.set_overwrite(channel, new).await? {
                    tracing::info!(
                        uid = %self.uid,
                        channel,
                        role,
                        "set the '{}' override in #{}: allow {:#x}, deny {:#x}",
                        role_info.name,
                        c.name,
                        new.allow.0,
                        new.deny.0
                    );
                    let changed = entry(AuditKind::ChannelPermissions, subject(channel, &c.name));
                    ctx.log_action(AuditEntry {
                        channel: Some(c.kind),
                        role: Some(subject(role, &role_info.name)),
                        changes: crate::audit::override_changes(old, new),
                        ..changed
                    })
                    .await;
                    ctx.channels_changed(None).await?;
                } else {
                    self.error("no such channel");
                }
            }
            AdminAction::ServerUpdate { install } => {
                check!(self.need(&rank, Permissions::ADMINISTRATOR));
                crate::update::request(&ctx, self.tx.clone(), install);
            }
            AdminAction::TransferOwnership { uid } => {
                if !ctx.is_owner(&self.uid).await? {
                    self.error("only the server's owner can transfer ownership");
                    return Ok(());
                }
                self.permitted();
                if uid == self.uid {
                    self.error("you already own this server");
                    return Ok(());
                }
                let Some(member) = ctx.db.member(&uid).await? else {
                    self.error("nobody with that UID has been here");
                    return Ok(());
                };
                if member.banned {
                    self.error(format!("{} is banned", member.nickname));
                    return Ok(());
                }
                // Nobody can time the owner out, so nor can someone who is become it.
                if ctx.timeouts.is(&uid) {
                    self.error(format!("{} is timed out", member.nickname));
                    return Ok(());
                }
                if ctx.db.transfer_owner(&self.uid, &uid).await? {
                    ctx.announce_owner().await?;
                } else {
                    self.error("only the server's owner can transfer ownership");
                }
            }
        }
        Ok(())
    }

    async fn send_integrations(&self) -> anyhow::Result<()> {
        if let Some(me) = self.me() {
            let listing = crate::integrations::listing(&self.ctx, &me).await?;
            self.send(ServerMsg::Integrations(listing));
        }
        Ok(())
    }

    /// The channel `id` if I can see it, with what I may do there. A channel I can't see is
    /// treated like one that doesn't exist.
    fn channel_access(&self, id: ChannelId) -> Option<(Channel, Permissions)> {
        let me = self.me()?;
        let channels = self.ctx.channels();
        let channel = channels.iter().find(|c| c.id == id)?;
        let perms = me.channel_permissions(&self.ctx.roles(), channel);
        perms.has(Permissions::VIEW_CHANNELS).then(|| (channel.clone(), perms))
    }

    /// [`Self::channel_access`], if I may do `need` there; otherwise tells the client why not, with
    /// `missing` if I can't see it.
    fn channel_for(&self, id: ChannelId, need: Permissions, missing: &str) -> Option<(Channel, Permissions)> {
        let access = self.channel_access(id);
        if access.is_none() {
            self.error(missing);
        }
        access.filter(|(channel, perms)| self.need_in(channel, *perms, need))
    }

    fn visible_channels(&self) -> Vec<Channel> {
        self.me().map(|me| self.ctx.visible_channels(&me)).unwrap_or_default()
    }

    /// `body` with links to the channels I can see for their names.
    fn link_channels(&self, body: &str) -> String {
        crate::channel_links::tag(body, &self.visible_channels())
    }

    /// True if `perms` (mine in `channel`) include `need`; otherwise tells the client.
    fn need_in(&self, channel: &Channel, perms: Permissions, need: Permissions) -> bool {
        if perms.has(need) {
            return true;
        }
        let label = permission_info(need).map_or("required", |p| p.label);
        self.error(format!("you need the {label} permission in #{} to do that", channel.name));
        false
    }

    /// A [`AdminAction::MoveChannel`] index counts the channels the mover can see. This turns it
    /// into one among all of them: just before the channel it would land before, or the end.
    fn index_among_all(&self, moving: ChannelId, category: Option<CategoryId>, index: usize) -> usize {
        let Some(me) = self.me() else { return index };
        let (channels, roles) = (self.ctx.channels(), self.ctx.roles());
        // The cache is in sidebar order, as the database orders a category for moving.
        let all: Vec<&Channel> = channels.iter().filter(|c| c.category == category && c.id != moving).collect();
        let seen: Vec<usize> = (0..all.len())
            .filter(|&i| me.channel_permissions(&roles, all[i]).has(Permissions::VIEW_CHANNELS))
            .collect();
        seen.get(index).copied().unwrap_or(all.len())
    }

    /// The flood limit and the channel's slow mode, checked in memory. `bypass` (Bypass slow mode
    /// in this channel) skips the slow mode. Refuses with [`ServerMsg::TextTooSoon`] and returns
    /// false when it's too soon.
    async fn text_allowed(&self, channel: ChannelId, bypass: bool) -> anyhow::Result<bool> {
        match crate::slow_mode::check(&self.ctx, &self.uid, channel, bypass).await? {
            Some((retry_after_ms, reason)) => {
                self.send(ServerMsg::TextTooSoon { channel, retry_after_ms, reason });
                Ok(false)
            }
            None => Ok(true),
        }
    }

    /// Adds or takes back my reaction to a message, and tells everyone who can see it. Every
    /// reaction comes through here, from the app and IRC alike, so this is where who may react is
    /// decided.
    async fn react(&mut self, channel: ChannelId, message: MessageId, emoji: &str, add: bool) -> anyhow::Result<()> {
        let ctx = self.ctx.clone();
        // Before waiting for the lock, so a flood is turned away instead of queueing on it.
        if !self.reaction_limiter.take(std::time::Instant::now()) {
            self.error("you're reacting too fast; wait a moment");
            return Ok(());
        }
        let _guard = ctx.reaction_lock.lock().await;
        // Only now, so what changed while waiting (a permission, the channel, the emoji) counts.
        let Some((c, perms)) = self.channel_access(channel) else {
            self.error("no such message");
            return Ok(());
        };
        // Joining a reaction the message has, or taking yours back, needs nothing more than seeing
        // the channel. The database tells whether the message has it as it adds yours.
        let may_start = perms.has(Permissions::ADD_REACTIONS);
        let list = ctx.config().custom_emoji();
        let Some((key, name)) = crate::reactions::key(emoji, &list, add) else {
            self.error("that isn't an emoji you can react with");
            return Ok(());
        };
        let stored_name = if add {
            match ctx.db.add_reaction(channel, message, &self.uid, &key, name.as_deref(), may_start).await? {
                Reacting::Added => name,
                Reacting::Already => return Ok(()),
                Reacting::NotThere => {
                    let label = permission_info(Permissions::ADD_REACTIONS).map_or("", |p| p.label);
                    self.error(format!(
                        "that reaction isn't on the message now, and you need the {label} permission in #{} to add it",
                        c.name
                    ));
                    return Ok(());
                }
                Reacting::Full => {
                    self.error(format!("a message can have at most {} different reactions", reaction::MAX_KINDS));
                    return Ok(());
                }
                Reacting::NoMessage => {
                    self.error("no such message");
                    return Ok(());
                }
            }
        } else {
            match ctx.db.remove_reaction(channel, message, &self.uid, &key).await? {
                Some(name) => name,
                None => return Ok(()),
            }
        };
        let emoji = crate::reactions::emoji(&key, stored_name.as_deref(), &list);
        let reacted = ServerMsg::Reacted { channel, message, emoji, uid: self.uid.clone(), added: add };
        ctx.broadcast_in(channel, &reacted);
        Ok(())
    }

    /// Fills in the reactions of a page of history for me.
    async fn add_reactions(&self, channel: ChannelId, messages: &mut [TextMessage]) -> anyhow::Result<()> {
        let list = self.ctx.config().custom_emoji();
        self.ctx.db.add_reactions(channel, messages, &self.uid, &list).await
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
            here: Vec::new(),
        })
    }

    /// True if I hold `need` under the current roles; otherwise tells the client what's missing.
    fn require(&self, need: Permissions) -> bool {
        if let Some(why) = self.ctx.timeouts.refusal(&self.uid) {
            self.error(why);
            return false;
        }
        let roles = self.ctx.roles();
        self.me().is_some_and(|u| self.need(&u.hierarchy(&roles), need))
    }

    /// The admin action being handled is one I may do, so it gets its log line.
    fn permitted(&self) {
        self.admin_log.permitted.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// True if `rank` includes `need`; otherwise tells the client what's missing.
    fn need(&self, rank: &Hierarchy, need: Permissions) -> bool {
        if rank.perms.has(need) {
            self.permitted();
            return true;
        }
        let label = permission_info(need).map_or("required", |p| p.label);
        self.error(format!("you need the {label} permission to do that"));
        false
    }

    /// The permissions this client's version can show, and so change on a role.
    fn known_permissions(&self) -> Permissions {
        let mut known = Permissions::ALL;
        for (since, permission) in [
            (MANAGE_SOUNDBOARD_SINCE, Permissions::MANAGE_SOUNDBOARD),
            (integration::SINCE, Permissions::MANAGE_WEBHOOKS),
            (audit::SINCE, Permissions::VIEW_AUDIT_LOG),
            (timeouts::SINCE, Permissions::TIMEOUT_MEMBERS),
        ] {
            if self.version < since {
                known = known.difference(permission);
            }
        }
        known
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

    /// True if someone ranked `rank`, the server's `owner` or not, may edit `role`; otherwise says
    /// why not.
    fn may_edit_role(&self, rank: &Hierarchy, role: &Role, owner: bool) -> bool {
        if rank.may_edit_role(role, owner) {
            self.permitted();
            return true;
        }
        self.need(rank, Permissions::MANAGE_ROLES) && self.outranks_role(rank, role)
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

    /// True if a role may have `icon`; otherwise says why not, or parks `msg` until its picture is
    /// here.
    async fn role_icon_ok(&mut self, icon: Option<RoleIcon>, msg: &ClientMsg) -> anyhow::Result<bool> {
        match icon {
            None => {}
            Some(RoleIcon::Emoji(id)) => {
                if !self.ctx.config().custom_emoji().iter().any(|e| e.id == id) {
                    self.error("that emoji isn't on this server, so it can't be a role's icon");
                    return Ok(false);
                }
            }
            Some(RoleIcon::Image(hash)) => {
                if !self.have_image(Some(hash), msg).await? {
                    return Ok(false);
                }
                let bytes = self.ctx.db.image(&hash).await?.unwrap_or_default();
                if bytes.len() > role_icon::MAX_ICON_BYTES {
                    self.error(format!("role icons can be at most {} KB", role_icon::MAX_ICON_BYTES / 1024));
                    return Ok(false);
                }
                // The soundboard's clips are in the same store.
                if let Err(why) = image::validate(&bytes) {
                    self.error(why);
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn find_role<'a>(&self, roles: &'a [Role], id: RoleId) -> Option<&'a Role> {
        let role = roles.iter().find(|r| r.id == id);
        if role.is_none() {
            self.error("no such role");
        }
        role
    }

    /// True unless `without` would leave nobody (connected or not) with `ADMINISTRATOR` when
    /// somebody has it now, or an admin key with no role to grant when nobody has. Otherwise
    /// explains.
    async fn keeps_an_admin(&self, without: Without<'_>) -> anyhow::Result<bool> {
        let db = &self.ctx.db;
        if db.admin_count(without).await? > 0 {
            if !db.leaves_no_admin(without).await? {
                return Ok(true);
            }
            self.error("everyone else with the Administrator permission is timed out; end that first");
            return Ok(false);
        }
        if db.admin_count(Without::default()).await? == 0 {
            // Nobody has it, so whoever redeems an admin key will: that takes a role to grant.
            if without.role.is_none() || crate::db::admin_key_role(&self.ctx.roles(), without.role).is_some() {
                return Ok(true);
            }
            self.error(
                "nobody has the Administrator permission yet, and this is the last role an admin key could give \
                 them; give it to another role first",
            );
            return Ok(false);
        }
        self.error(
            "that would leave nobody with the Administrator permission, and nobody could manage the server; \
             give it to someone else first",
        );
        Ok(false)
    }

    /// True if I may set the minimum security level to `wanted`; otherwise explains. Everyone is
    /// held to the minimum each time they connect, returning members and administrators too, so
    /// one that's too high shuts them out until someone edits `config.toml` on the server.
    /// Raising it is refused past [`fireside_proto::MAX_MIN_SECURITY_LEVEL`], past the level I
    /// connected with, or past the level of anyone else holding `ADMINISTRATOR`. Keeping or
    /// lowering it locks nobody out who wasn't already.
    async fn may_require_level(&self, wanted: u8) -> anyhow::Result<bool> {
        let current = self.ctx.config().min_security_level;
        if wanted <= current {
            return Ok(true);
        }
        let max = fireside_proto::MAX_MIN_SECURITY_LEVEL;
        if wanted > max {
            self.error(format!("the minimum security level can be at most {max}"));
            return Ok(false);
        }
        let mine = self.me().map_or(0, |u| u.security_level);
        if wanted > mine {
            self.error(format!(
                "your own identity is at security level {mine}, so a minimum of {wanted} would lock you out; \
                 raise yours first"
            ));
            return Ok(false);
        }
        // My other devices are mine to bring up to it; this one has shown it can.
        let lowest = self.ctx.db.lowest_admin_level(&self.uid).await?;
        if let Some((name, level)) = lowest.filter(|(_, level)| wanted > *level) {
            // 0 is also what's stored for someone who hasn't connected since levels were recorded.
            self.error(if level == 0 {
                format!(
                    "{name} is an administrator whose security level this server doesn't know (they haven't \
                     connected since it began recording them), so a minimum of {wanted} could lock them out"
                )
            } else {
                format!(
                    "{name} is an administrator at security level {level}, so a minimum of {wanted} would lock \
                     them out"
                )
            });
            return Ok(false);
        }
        Ok(true)
    }

    /// Reloads the role cache and sends everyone the new list, then the channels they can now
    /// see. Anyone who may no longer be in their voice channel is taken out.
    async fn roles_changed(&self) -> anyhow::Result<()> {
        let roles = self.ctx.reload_roles().await?;
        self.ctx.hub.broadcast(&ServerMsg::RolesUpdated(roles.to_vec()));
        self.ctx.resend_channels(None).await;
        Ok(())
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

    /// What `category` is called, for the audit log. Empty for none.
    async fn category_name(&self, category: Option<CategoryId>) -> anyhow::Result<String> {
        let categories = self.ctx.db.categories().await?;
        Ok(categories.into_iter().find(|c| Some(c.id) == category).map(|c| c.name).unwrap_or_default())
    }

    /// Kicks or bans whoever is on session `target`: the person, so every session they have.
    async fn remove_session(&self, target: SessionId, reason: &str, ban: bool) -> anyhow::Result<()> {
        match self.ctx.hub.user(target) {
            Some(user) => self.settle(self.ctx.remove_member(self.session, &user.uid, reason, ban).await?),
            None => self.error("They've already left."),
        }
        Ok(())
    }

    /// Notes what came of an admin action checked elsewhere, and tells the client if it was refused.
    fn settle<T>(&self, outcome: Result<T, String>) {
        match outcome {
            Ok(_) => self.permitted(),
            Err(why) => self.error(why),
        }
    }

    async fn broadcast_categories(&self) -> anyhow::Result<()> {
        // So the lists go out in the order the changes were made, as channel lists do.
        let _guard = self.ctx.channel_lock.lock().await;
        let categories = self.ctx.db.categories().await?;
        self.ctx.hub.broadcast(&ServerMsg::CategoriesUpdated(categories));
        Ok(())
    }
}

/// A connection's refused admin actions are logged at most this often, so someone without
/// permissions can't fill the log by asking over and over.
const REFUSAL_LOG_GAP: Duration = Duration::from_secs(5);
/// Most characters of the reason logged with a refused admin action.
const MAX_LOGGED_REASON_CHARS: usize = 120;

/// What the checks make of the admin action being handled, for the line [`Client::admin`] logs
/// once it's done.
#[derive(Default)]
struct AdminLog {
    /// A permission the action needs was held (see [`Client::need`]).
    permitted: std::sync::atomic::AtomicBool,
    /// Why it was refused: the last error sent to the client.
    refused: std::sync::Mutex<Option<String>>,
    /// It's waiting for an image, and will be handled again when that arrives.
    parked: bool,
    /// When a refusal was last logged, and how many have gone unlogged since.
    last_refusal: Option<std::time::Instant>,
    unlogged: u32,
}

impl AdminLog {
    /// Forgets the action before.
    fn begin(&mut self) {
        *self.permitted.get_mut() = false;
        *self.refused.get_mut().unwrap() = None;
        self.parked = false;
    }

    /// The line to log for the action `what` (its [`admin_summary`]) now that it has been
    /// handled, if it gets one.
    fn finish(&mut self, what: &str, now: std::time::Instant) -> Option<String> {
        if let Some(why) = self.refused.get_mut().unwrap().take() {
            if self.last_refusal.is_some_and(|at| now.duration_since(at) < REFUSAL_LOG_GAP) {
                self.unlogged = self.unlogged.saturating_add(1);
                return None;
            }
            self.last_refusal = Some(now);
            let why: String = why.chars().take(MAX_LOGGED_REASON_CHARS).collect();
            let more = match std::mem::take(&mut self.unlogged) {
                0 => String::new(),
                n => format!(" ({n} more refused since the last one logged)"),
            };
            return Some(format!("admin action refused: {what}: {why:?}{more}"));
        }
        // No permission was needed where there turned out to be nothing to do (say, an edit that
        // changes nothing), which anyone can ask for: no line. Nor for one that's parked; it
        // gets its line when it's handled again.
        (*self.permitted.get_mut() && !self.parked).then(|| format!("admin action: {what}"))
    }
}

/// What an admin action is and what it targets, for the log: its kind, ids, flags and the
/// lengths of its text, never the text itself. Short whatever the action holds, which can be
/// a megabyte of text (see [`fireside_proto::MAX_FRAME`]) from someone with no permissions.
fn admin_summary(action: &AdminAction) -> String {
    let hash = |hash: &Option<ImageHash>| hash.as_ref().map_or_else(|| "none".to_owned(), image::to_hex);
    match action {
        AdminAction::UpdateServer { name, motd, icon, min_security_level } => format!(
            "update-server name_len={} motd_len={} icon={} min_security_level={min_security_level}",
            name.len(),
            motd.len(),
            hash(icon)
        ),
        AdminAction::CreateChannel { name, kind, category } => {
            format!("create-channel name_len={} kind={kind:?} category={category:?}", name.len())
        }
        AdminAction::UpdateChannel { channel, name, voice: _, topic, slow_mode_secs } => format!(
            "update-channel channel={channel} name_len={} topic_len={} slow_mode_secs={slow_mode_secs}",
            name.len(),
            topic.len()
        ),
        AdminAction::DeleteChannel { channel } => format!("delete-channel channel={channel}"),
        AdminAction::SetUserVoice { session, server_mute, server_deaf } => {
            format!("set-user-voice session={session} server_mute={server_mute} server_deaf={server_deaf}")
        }
        AdminAction::Kick { session, reason } => format!("kick session={session} reason_len={}", reason.len()),
        AdminAction::Ban { session, reason } => format!("ban session={session} reason_len={}", reason.len()),
        AdminAction::BanMember { uid, reason } => {
            format!("ban-member uid={} reason_len={}", id_or_len(uid), reason.len())
        }
        AdminAction::Unban { uid } => format!("unban uid={}", id_or_len(uid)),
        AdminAction::TimeOut { uid, secs, reason } => {
            format!("time-out uid={} secs={secs} reason_len={}", id_or_len(uid), reason.len())
        }
        AdminAction::LiftTimeout { uid } => format!("lift-timeout uid={}", id_or_len(uid)),
        AdminAction::CreateCategory { name } => format!("create-category name_len={}", name.len()),
        AdminAction::RenameCategory { category, name } => {
            format!("rename-category category={category} name_len={}", name.len())
        }
        AdminAction::DeleteCategory { category } => format!("delete-category category={category}"),
        AdminAction::MoveChannel { channel, category, index } => {
            format!("move-channel channel={channel} category={category:?} index={index}")
        }
        AdminAction::MoveCategory { category, index } => format!("move-category category={category} index={index}"),
        AdminAction::CreateRole { name, color: _, permissions, hoist, mentionable } => format!(
            "create-role name_len={} permissions={:#x} hoist={hoist} mentionable={mentionable}",
            name.len(),
            permissions.0
        ),
        AdminAction::UpdateRole { role, name, color: _, permissions, hoist, mentionable, icon, color_end: _ } => {
            let icon = match icon {
                None => "none".to_owned(),
                Some(RoleIcon::Emoji(id)) => format!("emoji-{id}"),
                Some(RoleIcon::Image(hash)) => image::to_hex(hash),
            };
            format!(
                "update-role role={role} name_len={} permissions={:#x} hoist={hoist} mentionable={mentionable} \
                 icon={icon}",
                name.len(),
                permissions.0
            )
        }
        AdminAction::DisconnectVoice { session } => format!("disconnect-voice session={session}"),
        AdminAction::AddEmoji { name, image } => {
            format!("add-emoji name={} image={}", id_or_len(name), image::to_hex(image))
        }
        AdminAction::DeleteEmoji { name } => format!("delete-emoji name={}", id_or_len(name)),
        AdminAction::RenameEmoji { from, to } => {
            format!("rename-emoji from={} to={}", id_or_len(from), id_or_len(to))
        }
        AdminAction::DeleteRole { role } => format!("delete-role role={role}"),
        AdminAction::MoveRole { role, position } => format!("move-role role={role} position={position}"),
        AdminAction::SetMemberRole { uid, role, granted } => {
            format!("set-member-role uid={} role={role} granted={granted}", id_or_len(uid))
        }
        AdminAction::PruneMembers { days, include_roles, dry_run } => {
            format!("prune-members days={days} include_roles={include_roles} dry_run={dry_run}")
        }
        AdminAction::SetChannelOverwrite { channel, role, change, allow, deny } => format!(
            "set-channel-overwrite channel={channel} role={role} change={:#x} allow={:#x} deny={:#x}",
            change.0, allow.0, deny.0
        ),
        AdminAction::ServerUpdate { install } => format!("server-update install={install}"),
        AdminAction::AddSound { name, clip } => {
            format!("add-sound name_len={} clip_len={}", name.len(), clip.len())
        }
        AdminAction::RenameSound { sound, name } => format!("rename-sound sound={sound} name_len={}", name.len()),
        AdminAction::DeleteSound { sound } => format!("delete-sound sound={sound}"),
        AdminAction::TransferOwnership { uid } => format!("transfer-ownership uid={}", id_or_len(uid)),
        AdminAction::Integration { action, .. } => crate::integrations::summary(action),
        AdminAction::ChangeAutomodWords { add, remove } => {
            format!("change-automod-words add={} remove={}", add.len(), remove.len())
        }
    }
}

/// `text` if it's short and plain enough to be an id (a UID, an emoji name); otherwise only how
/// long it is.
fn id_or_len(text: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    if (1..=32).contains(&text.len()) && text.bytes().all(plain) {
        text.to_owned()
    } else {
        format!("<{} bytes>", text.len())
    }
}

/// Something clients fetch: a picture or one of the soundboard's clips by its hash, or the piece
/// of an attached file that starts at an offset.
#[derive(Clone, Copy)]
enum Stored {
    Image(ImageHash),
    Sound(ImageHash),
    File(AttachmentId, u64),
}

impl Stored {
    /// What goes first when several are waiting: files, which someone is looking at, then
    /// pictures, then clips, which nobody has played yet.
    fn rank(self) -> usize {
        match self {
            Self::File(..) => 0,
            Self::Image(_) => 1,
            Self::Sound(_) => 2,
        }
    }

    /// Whether `msg` is the answer to one.
    fn answers(msg: &ServerMsg) -> bool {
        matches!(msg, ServerMsg::Image { .. } | ServerMsg::SoundClip { .. } | ServerMsg::AttachmentChunk { .. })
    }

    fn of(msg: &ClientMsg) -> Option<Self> {
        match *msg {
            ClientMsg::FetchImage { hash } => Some(Self::Image(hash)),
            ClientMsg::FetchSound { hash } => Some(Self::Sound(hash)),
            ClientMsg::FetchAttachment { id, offset } => Some(Self::File(id, offset)),
            _ => None,
        }
    }

    fn kind(self) -> Costly {
        match self {
            Self::Image(_) | Self::Sound(_) => Costly::Image,
            Self::File(..) => Costly::File,
        }
    }

    /// The answer for `session`, whose access to a file is checked now rather than when it asked.
    async fn answer(self, ctx: &Ctx, session: SessionId) -> anyhow::Result<ServerMsg> {
        Ok(match self {
            Self::Image(hash) => match ctx.db.image(&hash).await? {
                Some(bytes) => ServerMsg::Image { hash, bytes },
                None => ServerMsg::ImageUnavailable { hash },
            },
            Self::Sound(hash) => {
                // Only the soundboard's clips: avatars and icons live in the same store.
                let listed = ctx.config().sounds.iter().any(|e| image::from_hex(&e.clip) == Some(hash));
                let bytes = if listed { ctx.db.image(&hash).await? } else { None };
                ServerMsg::SoundClip { hash, bytes }
            }
            Self::File(id, offset) => {
                crate::attachments::fetch(ctx, ctx.hub.user(session).as_ref(), id, offset).await?
            }
        })
    }

    /// The answer that says the server has none.
    fn missing(self) -> ServerMsg {
        match self {
            Self::Image(hash) => ServerMsg::ImageUnavailable { hash },
            Self::Sound(hash) => ServerMsg::SoundClip { hash, bytes: None },
            Self::File(id, _) => ServerMsg::AttachmentUnavailable { id },
        }
    }
}

/// Most fetches of one connection that wait at once: as many as the app ever asks for.
const MAX_WAITING: usize = Costly::Image.allowance().0 as usize;

/// How many answers of other kinds a fetch lets go first, before it has a turn all the same.
const PATIENCE: usize = 4;

/// The fetches one connection is waiting for, by [`Stored::rank`], each with the time of its turn
/// in what [`Throttle`] allows.
#[derive(Default)]
struct Waiting {
    fetches: [VecDeque<(Stored, Instant)>; 3],
    /// How many answers went ahead of each kind since its last.
    passed: [usize; 3],
}

impl Waiting {
    /// Takes in what `new` has, up to [`MAX_WAITING`].
    fn take_in(&mut self, new: &mut mpsc::Receiver<(Stored, Instant)>) {
        while self.has_room()
            && let Ok(fetch) = new.try_recv()
        {
            self.push(fetch);
        }
    }

    fn has_room(&self) -> bool {
        self.fetches.iter().map(VecDeque::len).sum::<usize>() < MAX_WAITING
    }

    fn push(&mut self, fetch: (Stored, Instant)) {
        self.fetches[fetch.0.rank()].push_back(fetch);
    }

    /// When the first of them has its turn, unless there are none.
    fn next_turn(&self) -> Option<Instant> {
        self.fetches.iter().filter_map(|of_kind| Some(of_kind.front()?.1)).min()
    }

    /// The one to answer now: of the first kind there is, unless another has let [`PATIENCE`] go
    /// first. Those of one kind stay in order.
    fn pop(&mut self, now: Instant) -> Option<Stored> {
        let due = |rank: &usize| self.fetches[*rank].front().is_some_and(|(_, turn)| *turn <= now);
        let due: Vec<usize> = (0..self.fetches.len()).filter(due).collect();
        let next = *due.iter().find(|&&rank| self.passed[rank] >= PATIENCE).or(due.first())?;
        for rank in due {
            self.passed[rank] += 1;
        }
        self.passed[next] = 0;
        self.fetches[next].pop_front().map(|(fetch, _)| fetch)
    }
}

/// Answers one connection's fetches of files, pictures and sound clips, each no sooner than its
/// turn in what [`Throttle`] allows and once the client has read most of what it was sent already.
/// The app asks for every one it lacks at once, so they wait here as hashes, where they don't hold
/// up whatever it sends next. The answers go on the bulk stream of `bulk` if it's given, which
/// paces them itself, and otherwise beside the queue, one at a time.
async fn send_stored(
    ctx: Arc<Ctx>,
    session: SessionId,
    tx: Sender,
    bulk: Option<&quinn::Connection>,
    mut fetches: mpsc::Receiver<(Stored, Instant)>,
) {
    let mut bulk = bulk.map(crate::bulk::Answers::new);
    let answering = async {
        let mut waiting = Waiting::default();
        loop {
            waiting.take_in(&mut fetches);
            let Some(turn) = waiting.next_turn() else {
                let Some(fetch) = fetches.recv().await else { return };
                waiting.push(fetch);
                continue;
            };
            let wait = turn.saturating_duration_since(Instant::now());
            // Even a sleep of nothing lasts until the timer next ticks, which adds up over the
            // many pieces of a file.
            if !wait.is_zero() {
                tokio::select! {
                    // One of another kind may have its turn sooner.
                    Some(fetch) = fetches.recv(), if waiting.has_room() => waiting.push(fetch),
                    () = tokio::time::sleep(wait) => {}
                }
                continue;
            }
            let place = if bulk.is_some() {
                tx.caught_up().await;
                None
            } else {
                let Some(place) = tx.place_aside().await else { return };
                Some(place)
            };
            // Chosen only now that it can go: something more urgent may have been asked for.
            waiting.take_in(&mut fetches);
            let Some(fetch) = waiting.pop(Instant::now()) else { continue };
            // One that can't be read goes without: not worth ending the session for, which may be
            // in the middle of a request.
            let answer = fetch.answer(&ctx, session).await.unwrap_or_else(|e| {
                tracing::warn!("couldn't read what a client fetched: {e:#}");
                fetch.missing()
            });
            match (&mut bulk, place) {
                (Some(bulk), _) => bulk.send(&answer).await,
                (None, Some(place)) => place.send(Box::new(answer)),
                (None, None) => {}
            }
        }
    };
    tokio::select! {
        biased;
        () = tx.closed() => {}
        () = answering => {}
    }
    // The connection went: nobody is waiting for the fetches it left behind, but what it sent after
    // them is still read.
    while fetches.recv().await.is_some() {}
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

impl Ctx {
    /// Sends everyone `member` as it is now. How they joined is only for people who manage roles,
    /// as in the member list, since it names privilege keys.
    pub(crate) fn announce_member(&self, member: &Member) {
        let roles = self.roles();
        self.hub.send_each(None, |u| {
            let mut member = member.clone();
            if !u.permissions(&roles).has(Permissions::ASSIGN_ROLES) {
                member.joined_via = JoinMethod::Unknown;
            }
            ServerMsg::MemberUpdated(member)
        });
    }
}

/// `msg` as `session`'s client, on protocol `version`, can read it, or `None` if it has no use for it.
fn for_reader(mut msg: ServerMsg, version: u32, session: SessionId, ctx: &Ctx) -> Option<ServerMsg> {
    if version < channel_link::SINCE {
        crate::channel_links::for_older_client(&mut msg, ctx, session);
    }
    for_version(msg, version, ctx)
}

/// The part of [`for_reader`] that's the same for everyone on `version`.
fn for_version(mut msg: ServerMsg, version: u32, ctx: &Ctx) -> Option<ServerMsg> {
    if version < timeouts::SINCE {
        msg = crate::timeouts::for_older_client(msg)?;
    }
    if version < emoji::TOKENS_SINCE {
        untag_emoji(&mut msg, ctx);
    }
    if version < attachment::SINCE {
        crate::attachments::name_attachments(&mut msg);
    }
    if version < VOICE_CHAT_SINCE {
        msg = crate::voice_chat::for_older_client(msg, &ctx.channels())?;
    }
    if let ServerMsg::Kicked { reason, banned } = &mut msg {
        *reason = bans::reason_for(std::mem::take(reason), *banned, version);
    }
    // These would only be skipped as unknown.
    let unknown = version < reaction::SINCE && matches!(msg, ServerMsg::Reacted { .. })
        || version < READS_SINCE && matches!(msg, ServerMsg::ReadState(_))
        || version < OWNER_SINCE && matches!(msg, ServerMsg::ServerOwner { .. })
        || version < BANS_SINCE && matches!(msg, ServerMsg::BanAdded(_) | ServerMsg::BanLifted { .. })
        || version < audit::SINCE && matches!(msg, ServerMsg::AuditLog { .. } | ServerMsg::AuditLogged(_))
        || version < fireside_proto::automod::SINCE
            && matches!(
                msg,
                ServerMsg::HeldMessages(_)
                    | ServerMsg::MessageHeld(_)
                    | ServerMsg::HeldReviewed(_)
                    | ServerMsg::AutomodWords(_)
            )
        || version < role_icon::SINCE && matches!(msg, ServerMsg::RoleUpdateDone { .. })
        || version < SIGN_IN_SINCE && matches!(msg, ServerMsg::SignIn(_));
    if unknown {
        return None;
    }
    if version < integration::SINCE { crate::integrations::for_older_client(msg) } else { Some(msg) }
}

/// The messages people wrote in channels that `msg` carries.
pub(crate) fn messages_mut(msg: &mut ServerMsg) -> &mut [TextMessage] {
    match msg {
        ServerMsg::Text(m) | ServerMsg::MessageEdited(m) | ServerMsg::PinChanged(m) => std::slice::from_mut(m),
        ServerMsg::History { messages, .. }
        | ServerMsg::HistoryBefore { messages, .. }
        | ServerMsg::HistoryAround { messages, .. }
        | ServerMsg::SearchResults { messages, .. }
        | ServerMsg::Mentions { messages, .. }
        | ServerMsg::Pins { messages, .. } => messages,
        _ => &mut [],
    }
}

/// For a client before [`emoji::TOKENS_SINCE`]: the server's emoji in messages as `:name:`,
/// which it reads by name.
fn untag_emoji(msg: &mut ServerMsg, ctx: &Ctx) {
    let messages = messages_mut(msg);
    if messages.is_empty() {
        return;
    }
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
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use crate::test_db::TempDb;
    use fireside_proto::integration::{AppSetup, IntegrationAction};
    use fireside_proto::{EVERYONE_ROLE, MAX_IMAGE_BYTES};

    /// A server with a fresh database in a folder of its own, removed when the guard drops.
    pub(crate) struct Server {
        pub(crate) ctx: Arc<Ctx>,
        pub(crate) path: std::path::PathBuf,
        _guard: TempDb,
    }

    /// The defaults, with attached files in a folder of the test's own.
    fn test_config(db: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.attachments.dir = db.with_extension("files");
        config
    }

    pub(crate) async fn server() -> Server {
        let (db, guard) = TempDb::open().await;
        let path = guard.path().to_owned();
        let ctx = Arc::new(Ctx::new(test_config(&path), path.with_extension("toml"), db).await.unwrap());
        Server { ctx, path, _guard: guard }
    }

    impl Server {
        /// Stops the server and starts it again on the same database: nobody's connected, and
        /// only what was stored is left.
        pub(crate) async fn restart(&mut self) {
            let db = Db::open_unflushed(&self.path).await.unwrap();
            let path = self.path.with_extension("toml");
            let config = if path.exists() { Config::load_or_create(&path).unwrap() } else { test_config(&self.path) };
            self.ctx = Arc::new(Ctx::new(config, path, db).await.unwrap());
        }
    }

    /// The Administrator role the first migration makes.
    const ADMIN_ROLE: RoleId = 1;

    /// One device of `uid`, signed in as the handshake would leave it, with its outbound queue.
    pub(crate) struct Device {
        client: Client,
        rx: outbox::Receiver,
    }

    impl Device {
        pub(crate) async fn connect(ctx: &Arc<Ctx>, uid: &str, admin: bool) -> Self {
            Self::with_roles(ctx, uid, if admin { &[ADMIN_ROLE] } else { &[] }).await
        }

        pub(crate) async fn with_roles(ctx: &Arc<Ctx>, uid: &str, roles: &[RoleId]) -> Self {
            let first_seen = ctx.db.upsert_user(uid, &[0; 32], uid, 8).await.unwrap().first_seen;
            for role in roles {
                ctx.db.set_member_role(uid, *role, true).await.unwrap();
            }
            let session = ctx.hub.next_session_id();
            let info = UserInfo {
                session,
                uid: uid.into(),
                nickname: uid.into(),
                avatar: None,
                roles: roles.to_vec(),
                first_seen,
                voice_channel: None,
                voice: VoiceState::default(),
                security_level: 8,
                profile: UserProfile::default(),
                public_key: [0; 32],
                presence: Default::default(),
                idle: false,
                entry_sound: None,
            };
            let (tx, rx) = outbox::channel();
            ctx.hub.register(info, tx.clone(), None, 100).unwrap();
            Self { client: Client::new(session, uid.into(), tx, ctx.clone()), rx }
        }

        /// The same on protocol `version`.
        pub(crate) fn speaking(mut self, version: u32) -> Self {
            self.client.version = version;
            self
        }

        pub(crate) fn session(&self) -> SessionId {
            self.client.session
        }

        /// Closes the connection, as the end of a session does.
        pub(crate) fn disconnect(self) {
            self.client.ctx.hub.remove(self.client.session);
        }

        pub(crate) async fn send(&mut self, msg: ClientMsg) {
            // As the connection does: what waited for an upload comes after it.
            let mut queue = VecDeque::from([msg]);
            while let Some(msg) = queue.pop_front() {
                self.client.handle(msg, &mut queue).await.unwrap();
            }
        }

        /// Everything queued for this device so far, as it's written to its connection.
        pub(crate) fn received(&mut self) -> Vec<ServerMsg> {
            let Client { version, session, ctx, .. } = &self.client;
            let queued = std::iter::from_fn(|| self.rx.try_recv().ok());
            queued.filter_map(|msg| for_reader(msg, *version, *session, ctx)).collect()
        }
    }

    #[tokio::test]
    async fn anyone_may_list_members_but_only_role_managers_see_how_they_joined() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        s.ctx.db.upsert_user("gone", &[0; 32], "gone", 8).await.unwrap();
        let listed = |d: &mut Device| {
            d.received().into_iter().find_map(|m| match m {
                ServerMsg::Members(list) => Some(list),
                _ => None,
            })
        };

        ash.send(ClientMsg::FetchMembers).await;
        let list = listed(&mut ash).expect("members listed without ASSIGN_ROLES");
        let mut uids: Vec<&str> = list.iter().map(|m| m.uid.as_str()).collect();
        uids.sort();
        assert_eq!(uids, ["admin", "ash", "gone"], "offline ones too");
        assert!(list.iter().all(|m| m.joined_via == JoinMethod::Unknown));

        admin.send(ClientMsg::FetchMembers).await;
        let list = listed(&mut admin).unwrap();
        assert!(list.iter().all(|m| m.joined_via == JoinMethod::Invite));
    }

    #[tokio::test]
    async fn only_role_managers_hear_how_someone_joined_when_they_change() {
        let s = server().await;
        let mods = s.ctx.db.create_role("Mods", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        s.ctx.db.record_join_key("ash", "0123456789abcdef", "admin").await.unwrap();
        let via_key = JoinMethod::PrivilegeKey { key: "01234567".into(), group: "admin".into() };
        let heard = |d: &mut Device| -> Vec<JoinMethod> {
            let joined = |m: ServerMsg| if let ServerMsg::MemberUpdated(m) = m { Some(m.joined_via) } else { None };
            d.received().into_iter().filter_map(joined).collect()
        };

        for action in [
            AdminAction::SetMemberRole { uid: "ash".into(), role: mods, granted: true },
            AdminAction::SetMemberRole { uid: "ash".into(), role: mods, granted: false },
            AdminAction::BanMember { uid: "ash".into(), reason: String::new() },
        ] {
            admin.send(ClientMsg::Admin(action)).await;
            assert_eq!(heard(&mut admin), std::slice::from_ref(&via_key));
            assert_eq!(heard(&mut misty), [JoinMethod::Unknown]);
            assert!(heard(&mut ash).iter().all(|joined| *joined == JoinMethod::Unknown));
        }
    }

    #[tokio::test]
    async fn an_error_while_signing_in_leaves_nobody_online() {
        let s = server().await;
        s.ctx.config.write().unwrap().min_security_level = 0;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        // First read once they're registered.
        sqlx::query("DROP TABLE scheduled_messages").execute(&s.ctx.db.pool).await.unwrap();
        let identity = fireside_identity::Identity::generate("ash").unwrap();
        let uid = identity.uid().to_string();
        let (_conn, _send, mut recv) = crate::owner::tests::knock(&s, &identity, None).await;
        let answer = timeout(SOON, read_frame::<_, ServerMsg>(&mut recv)).await.expect("the connection ends");
        assert!(answer.is_err(), "{answer:?}");

        let heard = misty.received();
        assert!(heard.iter().any(|m| matches!(m, ServerMsg::UserJoined(u) if u.uid == uid)), "{heard:?}");
        assert!(heard.iter().any(|m| matches!(m, ServerMsg::UserLeft { .. })), "{heard:?}");
        assert!(s.ctx.hub.sessions_of(&uid).is_empty());
    }

    #[tokio::test]
    async fn two_people_cant_delete_the_last_two_text_channels_at_once() {
        let s = server().await;
        let general = general(&s.ctx);
        let other = s.ctx.db.create_channel("other", ChannelKind::Text, None).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let mut ash = Device::connect(&s.ctx, "ash", true).await;
        let mut misty = Device::connect(&s.ctx, "misty", true).await;
        let delete = |channel| ClientMsg::Admin(AdminAction::DeleteChannel { channel });
        tokio::join!(ash.send(delete(general)), misty.send(delete(other)));

        let refused = [errors(&ash.received()), errors(&misty.received())].concat();
        assert_eq!(refused, ["a server needs at least one text channel"]);
        let left = s.ctx.db.channels().await.unwrap();
        assert_eq!(left.iter().filter(|c| c.kind == ChannelKind::Text).count(), 1);
    }

    /// Names in each category list in `msgs`.
    fn category_lists(msgs: &[ServerMsg]) -> Vec<Vec<String>> {
        let names = |m: &ServerMsg| match m {
            ServerMsg::CategoriesUpdated(list) => Some(list.iter().map(|c| c.name.clone()).collect::<Vec<_>>()),
            _ => None,
        };
        msgs.iter().filter_map(names).collect()
    }

    #[tokio::test]
    async fn category_lists_are_read_when_its_their_turn_to_go_out() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let turn = s.ctx.channel_lock.lock().await;
        let meanwhile = async {
            while s.ctx.db.categories().await.unwrap().iter().all(|c| c.name != "First") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Long enough for a list that doesn't wait its turn to go out.
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.ctx.db.create_category("Second").await.unwrap();
            drop(turn);
        };
        let create = ClientMsg::Admin(AdminAction::CreateCategory { name: "First".into() });
        tokio::join!(admin.send(create), meanwhile);
        let lists = category_lists(&admin.received());
        assert!(lists.len() == 1 && lists[0].ends_with(&["First".into(), "Second".into()]), "{lists:?}");
    }

    #[tokio::test]
    async fn a_category_made_while_someone_signs_in_reaches_them() {
        let s = server().await;
        s.ctx.config.write().unwrap().min_security_level = 0;
        let identity = fireside_identity::Identity::generate("ash").unwrap();
        let uid = identity.uid().to_string();
        let turn = s.ctx.channel_lock.lock().await;
        let (_conn, _send, mut recv) = crate::owner::tests::knock(&s, &identity, None).await;
        let known = async {
            while s.ctx.hub.sessions_of(&uid).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(SOON, known).await.expect("they got in");
        // Long enough for them to read the list, if they don't wait their turn.
        tokio::time::sleep(Duration::from_millis(50)).await;
        s.ctx.db.create_category("New").await.unwrap();
        drop(turn);

        let told = async {
            loop {
                let msg = read_frame::<_, ServerMsg>(&mut recv).await.unwrap();
                if let Some(list) = category_lists(&[msg]).pop() {
                    return list;
                }
            }
        };
        let list = timeout(SOON, told).await.expect("told of the new category");
        assert_eq!(list.last().unwrap(), "New");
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
    async fn read_state_is_kept_from_older_clients() {
        let s = server().await;
        // Sent unasked, too, when another device or IRC moves the marker.
        let mut pc = Device::connect(&s.ctx, "ash", false).await;
        pc.send(ClientMsg::FetchReadState).await;
        let state = pc.received().into_iter().find(|m| matches!(m, ServerMsg::ReadState(_))).unwrap();
        assert_eq!(for_version(state.clone(), READS_SINCE - 1, &s.ctx), None);
        assert_eq!(for_version(state.clone(), PROTOCOL_VERSION, &s.ctx), Some(state));
        let lounge = named(&s.ctx, "Lounge");
        let typing = ServerMsg::Typing { channel: lounge, session: 1 };
        assert_eq!(for_version(typing.clone(), VOICE_CHAT_SINCE - 1, &s.ctx), None);
        assert_eq!(for_version(typing.clone(), VOICE_CHAT_SINCE, &s.ctx), Some(typing));
        let other = ServerMsg::Error { message: "no".into() };
        assert_eq!(for_version(other.clone(), READS_SINCE - 1, &s.ctx), Some(other));
    }

    #[tokio::test]
    async fn older_clients_arent_told_of_the_owner() {
        let s = server().await;
        for uid in [None, Some("ash".to_owned())] {
            let owner = ServerMsg::ServerOwner { uid };
            assert_eq!(for_version(owner.clone(), OWNER_SINCE - 1, &s.ctx), None);
            assert_eq!(for_version(owner.clone(), OWNER_SINCE, &s.ctx), Some(owner));
        }
    }

    #[tokio::test]
    async fn emoji_go_in_by_id_and_older_clients_get_names() {
        let s = server().await;
        add_emoji(&s.ctx, "parrot");
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let body = "hi :Parrot: `:parrot:`".to_owned();
        let text = |body: &str, reply_to| ClientMsg::SendText {
            channel: general,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to,
            attachments: Vec::new(),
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

    /// Gives `uid`'s identity security level `level`, as its connecting at that level would.
    async fn set_level(ctx: &Ctx, uid: &str, level: u8) {
        ctx.db.upsert_user(uid, &[0; 32], uid, level).await.unwrap();
        ctx.hub.update_identity(uid, |u| u.security_level = level);
    }

    fn update_server(name: &str, min_security_level: u8) -> ClientMsg {
        ClientMsg::Admin(AdminAction::UpdateServer {
            name: name.into(),
            motd: String::new(),
            icon: None,
            min_security_level,
        })
    }

    #[tokio::test]
    async fn raising_the_minimum_security_level_locks_no_administrator_out() {
        let s = server().await;
        let settings = || {
            let config = s.ctx.config();
            (config.name.clone(), config.min_security_level)
        };
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        set_level(&s.ctx, "admin", 30).await;
        // Another administrator, away, whose identity is at level 12.
        s.ctx.db.upsert_user("owner", &[0; 32], "owner", 12).await.unwrap();
        s.ctx.db.set_member_role("owner", ADMIN_ROLE, true).await.unwrap();
        // Someone who isn't one, at level 8, doesn't hold it back.
        let _ash = Device::connect(&s.ctx, "ash", false).await;
        admin.received();

        // Nobody's identity reaches 64, so nobody could connect again. Then past the cap, past the
        // admin's own level, and past the other administrator's.
        for (level, why) in [(64, "at most 40"), (41, "at most 40"), (31, "your own identity"), (13, "owner")] {
            admin.send(update_server("Locked", level)).await;
            let refused = errors(&admin.received());
            assert!(refused.len() == 1 && refused[0].contains(why), "level {level}: {refused:?}");
            // Nothing in the request was applied.
            assert_eq!(settings(), ("My Fireside".to_owned(), 8));
        }

        // Up to the lowest of them is fine, and everyone hears of it.
        admin.send(update_server("Hearth", 12)).await;
        let msgs = admin.received();
        assert_eq!(errors(&msgs), Vec::<String>::new());
        assert!(msgs.iter().any(|m| matches!(m, ServerMsg::ServerUpdated(info) if info.min_security_level == 12)));
        assert_eq!(settings(), ("Hearth".to_owned(), 12));

        // A minimum set in config.toml that's already past all that can stay while other
        // settings change, and can come down, but can't go further up.
        s.ctx.update_config(|c| c.min_security_level = 50).unwrap();
        admin.send(update_server("Campfire", 50)).await;
        assert_eq!(errors(&admin.received()), Vec::<String>::new());
        assert_eq!(settings(), ("Campfire".to_owned(), 50));
        admin.send(update_server("Campfire", 51)).await;
        assert_eq!(errors(&admin.received()).len(), 1);
        admin.send(update_server("Campfire", 10)).await;
        assert_eq!(errors(&admin.received()), Vec::<String>::new());
        assert_eq!(settings(), ("Campfire".to_owned(), 10));

        // Edit server alone is held to the same: its holder's own level, then the administrators'.
        let editors = s.ctx.db.create_role("Editors", None, Permissions::EDIT_SERVER, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut editor = Device::with_roles(&s.ctx, "editor", &[editors]).await;
        editor.send(update_server("Campfire", 11)).await;
        assert!(errors(&editor.received())[0].contains("your own identity"));
        set_level(&s.ctx, "editor", 40).await;
        editor.received();
        editor.send(update_server("Campfire", 13)).await;
        assert!(errors(&editor.received())[0].contains("owner"));
        assert_eq!(settings(), ("Campfire".to_owned(), 10));
        editor.send(update_server("Campfire", 12)).await;
        assert_eq!(errors(&editor.received()), Vec::<String>::new());
        assert_eq!(settings(), ("Campfire".to_owned(), 12));

        // An administrator from before levels were recorded (stored as 0) holds it where it is.
        s.ctx.db.upsert_user("elder", &[0; 32], "elder", 0).await.unwrap();
        s.ctx.db.set_member_role("elder", ADMIN_ROLE, true).await.unwrap();
        s.ctx.db.upsert_user("owner", &[0; 32], "owner", 40).await.unwrap();
        admin.send(update_server("Campfire", 13)).await;
        let refused = errors(&admin.received());
        assert!(
            refused.len() == 1 && refused[0].contains("elder") && refused[0].contains("doesn't know"),
            "{refused:?}"
        );
        assert_eq!(settings(), ("Campfire".to_owned(), 12));
    }

    /// What's logged on this thread, from [`Logged::listen`] until its guard is dropped.
    #[derive(Clone, Default)]
    pub(crate) struct Logged(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Logged {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Logged {
        /// Hears this thread until the guard is dropped. tracing settles whether a log statement
        /// is heard at all when the first thread reaches it, and with one listener it asks only
        /// that thread's: another test getting there first, with none, would silence it here
        /// too. A second listener that hears nothing makes it ask on every thread instead.
        pub(crate) fn listen(&self) -> (tracing::subscriber::DefaultGuard, tracing::Dispatch) {
            let log = self.clone();
            let hears = tracing_subscriber::fmt().with_ansi(false).with_writer(move || log.clone()).finish();
            let guard = tracing::subscriber::set_default(hears);
            (guard, tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()))
        }

        /// The lines logged since the last call.
        pub(crate) fn take(&self) -> Vec<String> {
            let bytes = std::mem::take(&mut *self.0.lock().unwrap());
            String::from_utf8(bytes).unwrap().lines().map(str::to_owned).collect()
        }
    }

    #[tokio::test]
    async fn admin_actions_are_logged_after_the_checks_and_in_brief() {
        let s = server().await;
        let general = s.ctx.db.channels().await.unwrap().into_iter().find(|c| c.kind == ChannelKind::Text).unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let log = Logged::default();
        let _listening = log.listen();

        // Someone with no permissions sends about the most text a frame carries, again and again.
        let reason = "x".repeat(fireside_proto::MAX_FRAME - 1024);
        for _ in 0..5 {
            ash.send(ClientMsg::Admin(AdminAction::Kick { session: admin.session(), reason: reason.clone() })).await;
        }
        assert_eq!(errors(&ash.received()).len(), 5);
        // One short line for the lot.
        let lines = log.take();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let expected = format!("admin action refused: kick session={} reason_len={}", admin.session(), reason.len());
        assert!(lines[0].contains(&expected) && lines[0].contains("uid=ash"), "{lines:?}");
        assert!(lines[0].len() < 400, "{} bytes", lines[0].len());

        // An edit that changes nothing needs no permission, so it's nothing to log either.
        ash.send(ClientMsg::Admin(AdminAction::UpdateChannel {
            channel: general.id,
            name: general.name.clone(),
            voice: general.voice,
            topic: general.topic.clone(),
            slow_mode_secs: general.slow_mode_secs,
        }))
        .await;
        assert_eq!(errors(&ash.received()), Vec::<String>::new());
        assert_eq!(log.take(), Vec::<String>::new());

        // What someone with the permission does is logged every time, without its text.
        for name in ["Secret plans", "More of them"] {
            admin.send(ClientMsg::Admin(AdminAction::CreateCategory { name: name.into() })).await;
        }
        let lines = log.take();
        assert_eq!(lines.len(), 2, "{lines:?}");
        for line in &lines {
            assert!(line.contains("admin action: create-category name_len=12") && line.contains("uid=admin"), "{line}");
            assert!(!line.contains("Secret") && !line.contains("More"), "{line}");
        }
    }

    #[test]
    fn refused_admin_actions_are_logged_once_in_a_while() {
        let mut log = AdminLog::default();
        let start = std::time::Instant::now();
        let mut refused = |why: &str, after: Duration| {
            log.begin();
            *log.refused.get_mut().unwrap() = Some(why.to_owned());
            log.finish("kick session=1 reason_len=4", start + after)
        };
        let line = refused("you need the Kick members permission", Duration::ZERO).unwrap();
        assert_eq!(line, "admin action refused: kick session=1 reason_len=4: \"you need the Kick members permission\"");
        // The next ones are counted, and the count goes out with the next line.
        for ms in [1, 2000, 4999] {
            assert_eq!(refused("no", Duration::from_millis(ms)), None);
        }
        let line = refused("no", REFUSAL_LOG_GAP).unwrap();
        assert!(line.ends_with("\"no\" (3 more refused since the last one logged)"), "{line}");
        // The reason is cut short, with nothing in it that could start a line of its own.
        let line = refused(&"line\nbreak ".repeat(1000), REFUSAL_LOG_GAP * 2).unwrap();
        assert!(line.len() < 250 && !line.contains('\n'), "{line}");

        // Allowed is logged every time; parked for an image, or with no permission needed, not.
        let mut handled = |permitted: bool, parked: bool| {
            log.begin();
            *log.permitted.get_mut() = permitted;
            log.parked = parked;
            log.finish("add-emoji name=parrot image=ab", start)
        };
        assert_eq!(handled(true, false).as_deref(), Some("admin action: add-emoji name=parrot image=ab"));
        assert_eq!(handled(true, false).as_deref(), Some("admin action: add-emoji name=parrot image=ab"));
        assert_eq!(handled(true, true), None);
        assert_eq!(handled(false, false), None);
    }

    #[test]
    fn admin_summaries_are_short_whatever_the_action_holds() {
        // A megabyte, with a line break and an escape sequence in it.
        let text = || "secret\n\u{1b}[31m ".repeat(fireside_proto::MAX_FRAME / 12);
        let (id, session, bits) = (i64::MIN, u32::MAX, Permissions(u64::MAX));
        let voice = fireside_proto::VoiceSettings::default();
        let integration = |action| AdminAction::Integration { id: session, action };
        let actions = [
            AdminAction::UpdateServer { name: text(), motd: text(), icon: Some([0xAB; 32]), min_security_level: 255 },
            AdminAction::CreateChannel { name: text(), kind: ChannelKind::Voice, category: Some(id) },
            AdminAction::UpdateChannel { channel: id, name: text(), voice, topic: text(), slow_mode_secs: u32::MAX },
            AdminAction::DeleteChannel { channel: id },
            AdminAction::SetUserVoice { session, server_mute: false, server_deaf: false },
            AdminAction::Kick { session, reason: text() },
            AdminAction::Ban { session, reason: text() },
            AdminAction::BanMember { uid: text(), reason: text() },
            AdminAction::Unban { uid: text() },
            AdminAction::CreateCategory { name: text() },
            AdminAction::RenameCategory { category: id, name: text() },
            AdminAction::DeleteCategory { category: id },
            AdminAction::MoveChannel { channel: id, category: Some(id), index: u32::MAX },
            AdminAction::MoveCategory { category: id, index: u32::MAX },
            AdminAction::CreateRole {
                name: text(),
                color: Some(u32::MAX),
                permissions: bits,
                hoist: false,
                mentionable: false,
            },
            AdminAction::UpdateRole {
                role: id,
                name: text(),
                color: Some(u32::MAX),
                permissions: bits,
                hoist: false,
                mentionable: false,
                icon: None,
                color_end: None,
            },
            AdminAction::DisconnectVoice { session },
            AdminAction::AddEmoji { name: text(), image: [0xAB; 32] },
            AdminAction::DeleteEmoji { name: text() },
            AdminAction::RenameEmoji { from: text(), to: text() },
            AdminAction::DeleteRole { role: id },
            AdminAction::MoveRole { role: id, position: i32::MIN },
            AdminAction::SetMemberRole { uid: text(), role: id, granted: false },
            AdminAction::PruneMembers { days: u32::MAX, include_roles: false, dry_run: false },
            AdminAction::SetChannelOverwrite { channel: id, role: id, change: bits, allow: bits, deny: bits },
            AdminAction::ServerUpdate { install: false },
            AdminAction::TransferOwnership { uid: text() },
            integration(IntegrationAction::CreateWebhook { channel: id, name: text(), avatar: None }),
            integration(IntegrationAction::UpdateWebhook { webhook: id, name: text(), avatar: None }),
            integration(IntegrationAction::RegenerateWebhook { webhook: id }),
            integration(IntegrationAction::SaveApp {
                app: Some(id),
                setup: AppSetup { name: text(), endpoint: text(), channels: vec![id; 1000], ..Default::default() },
            }),
            integration(IntegrationAction::RegenerateApp { app: id }),
        ];
        for action in &actions {
            let summary = admin_summary(action);
            assert!(summary.len() <= 160, "{} bytes: {summary}", summary.len());
            // Plain text on one line, with none of what the action said.
            assert!(summary.bytes().all(|b| b.is_ascii_graphic() || b == b' '), "{summary}");
            assert!(!summary.contains("secret"), "{summary}");
        }

        // What it does say: the kind, who or what it's aimed at, and how much text came with it.
        let kick = AdminAction::Kick { session: 7, reason: "spam".into() };
        assert_eq!(admin_summary(&kick), "kick session=7 reason_len=4");
        let uid = fireside_identity::Uid::from_public_key(&[7; 32]).to_string();
        let grant = AdminAction::SetMemberRole { uid: uid.clone(), role: 3, granted: true };
        assert_eq!(admin_summary(&grant), format!("set-member-role uid={uid} role=3 granted=true"));
        let rename = AdminAction::RenameEmoji { from: "parrot".into(), to: "party parrot".into() };
        assert_eq!(admin_summary(&rename), "rename-emoji from=parrot to=<12 bytes>");
    }

    #[tokio::test]
    async fn joining_voice_moves_you_off_your_other_device() {
        let s = server().await;
        let lounge = s.ctx.db.create_channel("Lounge", ChannelKind::Voice, None).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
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

    fn set_voice(session: SessionId, server_mute: bool, server_deaf: bool) -> ClientMsg {
        ClientMsg::Admin(AdminAction::SetUserVoice { session, server_mute, server_deaf })
    }

    /// `(server mute, server deafen)` of a device, as everyone sees it.
    fn server_voice(ctx: &Ctx, device: &Device) -> (bool, bool) {
        let voice = ctx.hub.user(device.session()).unwrap().voice;
        (voice.server_mute, voice.server_deaf)
    }

    /// What's stored: everyone server muted or deafened.
    async fn stored_voices(ctx: &Ctx) -> Vec<(String, bool, bool)> {
        ctx.db.server_voices().await.unwrap()
    }

    #[tokio::test]
    async fn a_server_mute_survives_reconnecting() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let (phone, pc) = (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "ash", false).await);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;

        admin.send(set_voice(phone.session(), true, false)).await;
        assert_eq!((server_voice(&s.ctx, &phone), server_voice(&s.ctx, &pc)), ((true, false), (true, false)));
        assert_eq!(stored_voices(&s.ctx).await, [("ash".to_owned(), true, false)]);

        // One device connecting again while the other is still here comes back muted.
        phone.disconnect();
        let phone = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(server_voice(&s.ctx, &phone), (true, false));

        // So does the first one back after every device left.
        phone.disconnect();
        pc.disconnect();
        assert!(s.ctx.hub.user_by_uid("ash").is_none());
        let pc = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(server_voice(&s.ctx, &pc), (true, false));
        // And every device after it, with everyone told so as they join.
        misty.received();
        let phone = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(server_voice(&s.ctx, &phone), (true, false));
        let joined: Vec<bool> = misty
            .received()
            .iter()
            .filter_map(|m| match m {
                ServerMsg::UserJoined(u) => Some(u.voice.server_mute),
                _ => None,
            })
            .collect();
        assert_eq!(joined, [true]);

        // Deafening as well keeps the mute; it's the person's, so the row is theirs alone.
        admin.send(set_voice(pc.session(), true, true)).await;
        assert_eq!((server_voice(&s.ctx, &phone), server_voice(&s.ctx, &pc)), ((true, true), (true, true)));
        assert_eq!(stored_voices(&s.ctx).await, [("ash".to_owned(), true, true)]);
        assert_eq!(server_voice(&s.ctx, &misty), (false, false));
    }

    #[tokio::test]
    async fn a_server_mute_survives_a_restart() {
        let mut s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let ash = Device::connect(&s.ctx, "ash", false).await;
        let brock = Device::connect(&s.ctx, "brock", false).await;
        admin.send(set_voice(ash.session(), true, false)).await;
        admin.send(set_voice(brock.session(), false, true)).await;
        drop((admin, ash, brock));

        s.restart().await;
        let (ash, brock) = (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "brock", false).await);
        let misty = Device::connect(&s.ctx, "misty", false).await;
        assert_eq!(server_voice(&s.ctx, &ash), (true, false));
        assert_eq!(server_voice(&s.ctx, &brock), (false, true));
        assert_eq!(server_voice(&s.ctx, &misty), (false, false));

        // Still theirs to lift: an unmute after the restart is the end of it.
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(set_voice(ash.session(), false, false)).await;
        drop((admin, ash, brock, misty));
        s.restart().await;
        let (ash, brock) = (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "brock", false).await);
        assert_eq!(server_voice(&s.ctx, &ash), (false, false));
        assert_eq!(server_voice(&s.ctx, &brock), (false, true));
    }

    #[tokio::test]
    async fn lifting_a_server_mute_clears_what_was_stored() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let (phone, pc) = (Device::connect(&s.ctx, "ash", false).await, Device::connect(&s.ctx, "ash", false).await);
        admin.send(set_voice(phone.session(), true, true)).await;
        assert_eq!(stored_voices(&s.ctx).await, [("ash".to_owned(), true, true)]);

        // Lifting one leaves the other, stored and on every device.
        admin.send(set_voice(pc.session(), false, true)).await;
        assert_eq!(stored_voices(&s.ctx).await, [("ash".to_owned(), false, true)]);
        assert_eq!((server_voice(&s.ctx, &phone), server_voice(&s.ctx, &pc)), ((false, true), (false, true)));

        // Lifting both leaves nothing, for the devices here and the next to connect.
        admin.send(set_voice(phone.session(), false, false)).await;
        assert!(stored_voices(&s.ctx).await.is_empty());
        assert_eq!((server_voice(&s.ctx, &phone), server_voice(&s.ctx, &pc)), ((false, false), (false, false)));
        phone.disconnect();
        pc.disconnect();
        let pc = Device::connect(&s.ctx, "ash", false).await;
        assert_eq!(server_voice(&s.ctx, &pc), (false, false));
    }

    #[tokio::test]
    async fn a_refused_server_mute_stores_nothing() {
        let s = server().await;
        let muters = s.ctx.db.create_role("Muters", None, Permissions::MUTE_MEMBERS, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let admin = Device::connect(&s.ctx, "admin", true).await;
        let mut muter = Device::with_roles(&s.ctx, "muter", &[muters]).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let misty = Device::connect(&s.ctx, "misty", false).await;
        let refused = |device: &mut Device| device.received().iter().any(|m| matches!(m, ServerMsg::Error { .. }));

        // Without the permission.
        ash.send(set_voice(misty.session(), true, false)).await;
        assert!(refused(&mut ash));
        // With one of the two it takes: the mute isn't applied without the deafen.
        muter.send(set_voice(misty.session(), true, true)).await;
        assert!(refused(&mut muter));
        // Against someone ranked above them.
        muter.send(set_voice(admin.session(), true, false)).await;
        assert!(refused(&mut muter));
        assert!(stored_voices(&s.ctx).await.is_empty());
        for device in [&admin, &misty] {
            assert_eq!(server_voice(&s.ctx, device), (false, false));
        }
        misty.disconnect();
        let misty = Device::connect(&s.ctx, "misty", false).await;
        assert_eq!(server_voice(&s.ctx, &misty), (false, false));

        // What they may do is stored.
        muter.send(set_voice(misty.session(), true, false)).await;
        assert!(!refused(&mut muter));
        assert_eq!(stored_voices(&s.ctx).await, [("misty".to_owned(), true, false)]);
    }

    /// The channel called `name`.
    pub(crate) fn named(ctx: &Ctx, name: &str) -> ChannelId {
        ctx.channels().iter().find(|c| c.name == name).unwrap().id
    }

    /// The text channel every server starts with.
    pub(crate) fn general(ctx: &Ctx) -> ChannelId {
        named(ctx, "general")
    }

    pub(crate) async fn new_channel(ctx: &Ctx, name: &str, kind: ChannelKind) -> ChannelId {
        let id = ctx.db.create_channel(name, kind, None).await.unwrap();
        ctx.channels_changed(None).await.unwrap();
        id
    }

    /// Changes nothing about `channel` but its slow mode.
    pub(crate) fn slow_mode(ctx: &Ctx, channel: ChannelId, slow_mode_secs: u32) -> ClientMsg {
        let Channel { name, voice, topic, .. } = ctx.channels().iter().find(|c| c.id == channel).unwrap().clone();
        ClientMsg::Admin(AdminAction::UpdateChannel { channel, name, voice, topic, slow_mode_secs })
    }

    /// Gives the server an emoji. Its picture isn't there.
    pub(crate) fn add_emoji(ctx: &Ctx, name: &str) {
        let add = |c: &mut Config| {
            let id = c.new_emoji_id();
            c.emoji.insert(name.into(), crate::config::Emoji { id, image: "ab".repeat(32) });
        };
        ctx.update_config(add).unwrap();
    }

    /// `len` bytes that aren't all the same.
    pub(crate) fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    /// Has `d` send `msg`, and returns what it's sent after that.
    pub(crate) async fn ask(d: &mut Device, msg: ClientMsg) -> Vec<ServerMsg> {
        d.received();
        d.send(msg).await;
        d.received()
    }

    pub(crate) fn overwrite(channel: ChannelId, role: RoleId, allow: Permissions, deny: Permissions) -> ClientMsg {
        ClientMsg::Admin(AdminAction::SetChannelOverwrite {
            channel,
            role,
            change: fireside_proto::CHANNEL_PERMISSIONS,
            allow,
            deny,
        })
    }

    pub(crate) fn say(channel: ChannelId, body: &str) -> ClientMsg {
        ClientMsg::SendText {
            channel,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        }
    }

    /// Bodies of the messages a device was sent.
    pub(crate) fn texts(msgs: &[ServerMsg]) -> Vec<String> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::Text(t) => Some(t.body.clone()),
                _ => None,
            })
            .collect()
    }

    /// Names in the last channel list a device was sent.
    fn last_list(msgs: &[ServerMsg]) -> Option<Vec<String>> {
        msgs.iter().rev().find_map(|m| match m {
            ServerMsg::ChannelsUpdated(list) => Some(list.iter().map(|c| c.name.clone()).collect()),
            _ => None,
        })
    }

    pub(crate) fn errors(msgs: &[ServerMsg]) -> Vec<String> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::Error { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn private_channels_are_only_seen_and_heard_by_their_roles() {
        let s = server().await;
        let general = general(&s.ctx);
        let staff = s.ctx.db.create_channel("staff", ChannelKind::Text, None).await.unwrap();
        let mods = s.ctx.db.create_role("Mods", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut modr = Device::with_roles(&s.ctx, "mod", &[mods]).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;

        admin.send(overwrite(staff, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        admin.send(overwrite(staff, mods, Permissions::VIEW_CHANNELS, Permissions::NONE)).await;
        assert_eq!(errors(&admin.received()), Vec::<String>::new());
        // Each is sent the channels they can see.
        let ash_got = ash.received();
        assert_eq!(last_list(&ash_got).unwrap(), ["general", "Lounge", "Gaming", "AFK"]);
        assert!(last_list(&modr.received()).unwrap().contains(&"staff".to_owned()));

        // Only those who can see it hear what's said in it.
        modr.send(say(staff, "secret")).await;
        admin.send(say(general, "hello")).await;
        assert_eq!(texts(&admin.received()), ["secret", "hello"]);
        assert_eq!(texts(&modr.received()), ["secret", "hello"]);
        assert_eq!(texts(&ash.received()), ["hello"]);

        // To someone who can't see it, it's as if it didn't exist.
        ash.send(say(staff, "let me in")).await;
        ash.send(ClientMsg::FetchHistory { channel: staff }).await;
        ash.send(ClientMsg::FetchHistoryBefore { channel: staff, before: i64::MAX }).await;
        ash.send(ClientMsg::Typing { channel: staff }).await;
        let hello = s.ctx.db.history(staff).await.unwrap()[0].id;
        let edit = ClientMsg::EditMessage {
            channel: staff,
            message: hello,
            body: "boo".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
        };
        ash.send(edit).await;
        let got = ash.received();
        assert_eq!(errors(&got), ["no such channel", "no such message"]);
        assert!(!got.iter().any(|m| matches!(m, ServerMsg::History { .. } | ServerMsg::HistoryBefore { .. })));
        assert!(modr.received().is_empty());
        assert_eq!(s.ctx.db.history(staff).await.unwrap().len(), 1);

        // Giving them the role shows it to them (and only them).
        admin.send(ClientMsg::Admin(AdminAction::SetMemberRole { uid: "ash".into(), role: mods, granted: true })).await;
        assert!(last_list(&ash.received()).unwrap().contains(&"staff".to_owned()));
        assert_eq!(last_list(&modr.received()), None);
    }

    /// Every `PinChanged` a device was sent: (message id, pinned by).
    fn pin_changes(msgs: &[ServerMsg]) -> Vec<(i64, Option<String>)> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::PinChanged(t) => Some((t.id, t.pinned.as_ref().map(|p| p.by_uid.clone()))),
                _ => None,
            })
            .collect()
    }

    /// `(uid, emoji, added)` of every `Reacted` a device was sent.
    pub(crate) fn reacted(msgs: &[ServerMsg]) -> Vec<(String, String, bool)> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::Reacted { uid, emoji, added, .. } => Some((uid.clone(), emoji.clone(), *added)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn pinning_needs_the_permission_and_everyone_who_can_see_hears_of_it() {
        let s = server().await;
        let general = general(&s.ctx);
        let staff = s.ctx.db.create_channel("staff", ChannelKind::Text, None).await.unwrap();
        let pinners = s.ctx.db.create_role("Pinners", None, Permissions::PIN_MESSAGES, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut pinner = Device::with_roles(&s.ctx, "pinner", &[pinners]).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        admin.send(overwrite(staff, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        admin.send(say(general, "the rules")).await;
        admin.send(say(staff, "staff only")).await;
        let rules = s.ctx.db.history(general).await.unwrap()[0].id;
        let secret = s.ctx.db.history(staff).await.unwrap()[0].id;
        for d in [&mut admin, &mut pinner, &mut ash] {
            d.received();
        }
        let pin = |channel, message, pinned| ClientMsg::SetPinned { channel, message, pinned };

        // Without the permission, nothing happens.
        ash.send(pin(general, rules, true)).await;
        let got = ash.received();
        assert_eq!(errors(&got), ["you need the Pin messages permission in #general to do that"]);
        assert!(pin_changes(&got).is_empty());

        // With it, everyone who can see the channel hears, once.
        pinner.send(pin(general, rules, true)).await;
        pinner.send(pin(general, rules, true)).await;
        let by = Some("pinner".to_owned());
        assert_eq!(pin_changes(&ash.received()), [(rules, by.clone())]);
        assert_eq!(pin_changes(&pinner.received()), [(rules, by.clone())]);
        ash.send(ClientMsg::FetchPins { channel: general }).await;
        let listed = ash.received().into_iter().find_map(|m| match m {
            ServerMsg::Pins { channel, messages } => Some((channel, messages)),
            _ => None,
        });
        let (channel, messages) = listed.unwrap();
        assert_eq!((channel, messages.len(), messages[0].id), (general, 1, rules));
        assert_eq!(messages[0].pinned.as_ref().map(|p| p.by_nickname.as_str()), Some("pinner"));

        // A channel you can't see has nothing to pin or list.
        pinner.send(pin(staff, secret, true)).await;
        pinner.send(ClientMsg::FetchPins { channel: staff }).await;
        let got = pinner.received();
        assert_eq!(errors(&got), ["no such message"]);
        assert!(!got.iter().any(|m| matches!(m, ServerMsg::Pins { .. })));
        // Those who can see it hear of its pins; others don't.
        admin.received();
        admin.send(pin(staff, secret, true)).await;
        assert_eq!(pin_changes(&admin.received()), [(secret, Some("admin".to_owned()))]);
        assert!(pin_changes(&ash.received()).is_empty());

        // Unpinning is heard too.
        pinner.send(pin(general, rules, false)).await;
        assert_eq!(pin_changes(&ash.received()), [(rules, None)]);
        assert!(s.ctx.db.pins(general).await.unwrap().is_empty());
    }

    /// Refusing someone without Add new reactions an emoji the message doesn't have.
    const NOT_THERE: &str =
        "that reaction isn't on the message now, and you need the Add new reactions permission in #general to add it";

    /// Everyone's permissions, server-wide.
    fn everyone_may(permissions: Permissions) -> ClientMsg {
        save_role(EVERYONE_ROLE, permissions)
    }

    /// The reactions to `message` as `d` is sent them in history: (emoji, count).
    async fn reactions_in_history(d: &mut Device, channel: ChannelId, message: i64) -> Vec<(String, u32)> {
        d.received();
        d.send(ClientMsg::FetchHistory { channel }).await;
        let history = d.received().into_iter().find_map(|m| match m {
            ServerMsg::History { messages, .. } => Some(messages),
            _ => None,
        });
        let m = history.unwrap().into_iter().find(|m| m.id == message).unwrap();
        m.reactions.into_iter().map(|r| (r.emoji, r.count)).collect()
    }

    #[tokio::test]
    async fn without_add_new_reactions_you_can_only_join_those_there() {
        let s = server().await;
        add_emoji(&s.ctx, "parrot");
        let general = general(&s.ctx);
        let reactors = s.ctx.db.create_role("Reactors", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut brock = Device::with_roles(&s.ctx, "brock", &[reactors]).await;
        admin.send(say(general, "one")).await;
        admin.send(say(general, "two")).await;
        let ids: Vec<i64> = s.ctx.db.history(general).await.unwrap().iter().map(|m| m.id).collect();
        let (one, two) = (ids[0], ids[1]);
        let react =
            |message, emoji: &str, add| ClientMsg::React { channel: general, message, emoji: emoji.into(), add };
        let change = |uid: &str, emoji: &str, added| (uid.to_owned(), emoji.to_owned(), added);
        let without = Permissions::DEFAULT_EVERYONE.difference(Permissions::ADD_REACTIONS);
        let read_only = without.difference(Permissions::SEND_MESSAGES);
        let nothing = Permissions::NONE;

        // Denied by role, by the channel, and in read-only channels either way: all the same.
        let denied = [
            (without, nothing, nothing),
            (read_only, nothing, nothing),
            (Permissions::DEFAULT_EVERYONE, nothing, Permissions::ADD_REACTIONS),
            (Permissions::DEFAULT_EVERYONE, nothing, Permissions::ADD_REACTIONS | Permissions::SEND_MESSAGES),
        ];
        for (i, (everyone, allow, deny)) in denied.into_iter().enumerate() {
            admin.send(everyone_may(everyone)).await;
            admin.send(overwrite(general, EVERYONE_ROLE, allow, deny)).await;
            for d in [&mut admin, &mut ash, &mut brock] {
                d.client.reaction_limiter = Default::default();
            }
            for emoji in ["👍", "\u{2764}\u{fe0f}", "<:parrot:1>"] {
                admin.send(react(one, emoji, true)).await;
            }
            admin.received();
            ash.received();

            // Join them, however they're spelled, once.
            ash.send(react(one, "👍", true)).await;
            ash.send(react(one, "👍", true)).await;
            ash.send(react(one, "\u{2764}", true)).await;
            ash.send(react(one, "<:its_old_name:1>", true)).await;
            let joined = ["👍", "\u{2764}\u{fe0f}", "<:parrot:1>"].map(|e| change("ash", e, true));
            assert_eq!(reacted(&admin.received()), joined, "case {i}");
            let got = ash.received();
            assert_eq!((reacted(&got), errors(&got)), (joined.to_vec(), vec![]), "case {i}");

            // Nothing else: another emoji or skin tone, or the same one on another message.
            for (message, emoji) in [(one, "🎉"), (one, "👍🏽"), (two, "👍"), (two, "<:parrot:1>")] {
                ash.send(react(message, emoji, true)).await;
            }
            assert_eq!(errors(&ash.received()), [NOT_THERE; 4], "case {i}");
            assert!(reacted(&admin.received()).is_empty(), "case {i}");

            // Taken back and joined again while someone else has it there; not once nobody has.
            ash.client.reaction_limiter = Default::default();
            ash.send(react(one, "👍", false)).await;
            ash.send(react(one, "👍", true)).await;
            admin.send(react(one, "👍", false)).await;
            ash.send(react(one, "👍", false)).await;
            ash.send(react(one, "👍", true)).await;
            let got = ash.received();
            let [off, on] = [false, true].map(|added| change("ash", "👍", added));
            assert_eq!(reacted(&got), [off.clone(), on, change("admin", "👍", false), off], "case {i}");
            assert_eq!(errors(&got), [NOT_THERE], "case {i}");
            let left = vec![("\u{2764}\u{fe0f}".to_owned(), 2), ("<:parrot:1>".to_owned(), 2)];
            assert_eq!(reactions_in_history(&mut ash, general, one).await, left, "case {i}");
            assert!(reactions_in_history(&mut ash, general, two).await.is_empty(), "case {i}");
            for d in [&mut admin, &mut ash] {
                d.send(react(one, "\u{2764}", false)).await;
                d.send(react(one, "<:parrot:1>", false)).await;
            }
        }

        // Allowed by a role, server-wide or here, over a channel that denies everyone.
        brock.client.reaction_limiter = Default::default();
        brock.send(react(one, "🎉", true)).await;
        admin.send(overwrite(general, reactors, Permissions::ADD_REACTIONS, nothing)).await;
        brock.received();
        brock.send(react(one, "🎉", true)).await;
        ash.client.reaction_limiter = Default::default();
        ash.received();
        ash.send(react(one, "🎉", true)).await;
        assert_eq!(reacted(&brock.received()), [change("brock", "🎉", true), change("ash", "🎉", true)]);

        // A renamed emoji is still the one that's there; a deleted one can't be joined, as ever.
        admin.client.reaction_limiter = Default::default();
        admin.send(react(two, "<:parrot:1>", true)).await;
        s.ctx
            .update_config(|c| {
                let e = c.emoji.remove("parrot").unwrap();
                c.emoji.insert("bird".into(), e);
            })
            .unwrap();
        ash.received();
        ash.send(react(two, "<:parrot:1>", true)).await;
        assert_eq!(reacted(&ash.received()), [change("ash", "<:bird:1>", true)]);

        // Joining needs seeing the channel.
        admin.send(overwrite(general, EVERYONE_ROLE, nothing, Permissions::VIEW_CHANNELS)).await;
        ash.received();
        ash.send(react(one, "🎉", true)).await;
        assert_eq!(errors(&ash.received()), ["no such message"]);
    }

    /// The last person takes theirs back while someone without the permission joins it: whoever
    /// the server hears first, everyone ends up with what it stored, and a refusal comes after
    /// the change that caused it.
    #[tokio::test]
    async fn the_last_reaction_going_as_someone_joins_it() {
        let s = server().await;
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        admin.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::ADD_REACTIONS)).await;
        admin.send(say(general, "hello")).await;
        let message = s.ctx.db.history(general).await.unwrap()[0].id;
        let react = |add| ClientMsg::React { channel: general, message, emoji: "👍".into(), add };
        let mut outcomes = [0, 0];
        for round in 0..20 {
            for d in [&mut admin, &mut ash] {
                d.client.reaction_limiter = Default::default();
            }
            admin.send(react(true)).await;
            admin.received();
            ash.received();
            if round % 2 == 0 {
                tokio::join!(admin.send(react(false)), ash.send(react(true)));
            } else {
                tokio::join!(ash.send(react(true)), admin.send(react(false)));
            }
            let got = ash.received();
            let refused = errors(&got);
            // What each of them has on screen, from what was there and what they were told since.
            let shown = |msgs: &[ServerMsg], me: &str| {
                let mut list =
                    vec![fireside_proto::Reaction { emoji: "👍".into(), count: 1, uids: vec!["admin".into()] }];
                for (uid, emoji, added) in reacted(msgs) {
                    reaction::apply(&mut list, &emoji, &uid, added, Some(me));
                }
                list.into_iter().map(|r| (r.emoji, r.count)).collect::<Vec<_>>()
            };
            let (on_admin, on_ash) = (shown(&admin.received(), "admin"), shown(&got, "ash"));
            let stored = reactions_in_history(&mut ash, general, message).await;
            assert_eq!((&on_admin, &on_ash), (&stored, &stored), "round {round}");
            if refused.is_empty() {
                assert_eq!(stored, [("👍".to_owned(), 1)], "round {round}");
                outcomes[0] += 1;
            } else {
                assert_eq!(refused, [NOT_THERE], "round {round}");
                assert!(stored.is_empty(), "round {round}");
                assert!(matches!(got.last(), Some(ServerMsg::Error { .. })), "told it went before being refused");
                outcomes[1] += 1;
            }
            ash.send(react(false)).await;
        }
        assert!(outcomes.iter().all(|&n| n > 0), "both orders came up: {outcomes:?}");
    }

    /// A reaction waiting for its turn is held to what's allowed when that comes, not when it was
    /// asked for, and one over the rate limit doesn't wait at all.
    #[tokio::test]
    async fn a_waiting_reaction_goes_by_what_is_allowed_when_its_turn_comes() {
        let s = server().await;
        add_emoji(&s.ctx, "parrot");
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        admin.send(say(general, "hello")).await;
        let message = s.ctx.db.history(general).await.unwrap()[0].id;
        let react = |emoji: &str| ClientMsg::React { channel: general, message, emoji: emoji.into(), add: true };
        admin.send(react("🔥")).await;
        let there = vec![("🔥".to_owned(), 1)];

        // The permission goes while a new one waits, then the channel while one to join does.
        let changes =
            [(Permissions::ADD_REACTIONS, "👍", NOT_THERE), (Permissions::VIEW_CHANNELS, "🔥", "no such message")];
        for (deny, emoji, refusal) in changes {
            ash.received();
            let turn = s.ctx.reaction_lock.lock().await;
            tokio::join!(ash.send(react(emoji)), async {
                admin.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, deny)).await;
                drop(turn);
            });
            assert_eq!(errors(&ash.received()), [refusal]);
            assert_eq!(reactions_in_history(&mut admin, general, message).await, there);
            admin.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::NONE)).await;
        }

        // So does the emoji.
        ash.received();
        let turn = s.ctx.reaction_lock.lock().await;
        tokio::join!(ash.send(react("<:parrot:1>")), async {
            s.ctx.update_config(|c| c.emoji.clear()).unwrap();
            drop(turn);
        });
        assert_eq!(errors(&ash.received()), ["that isn't an emoji you can react with"]);
        assert_eq!(reactions_in_history(&mut admin, general, message).await, there);

        // Over the limit, it's refused with the lock still held.
        let now = std::time::Instant::now();
        while ash.client.reaction_limiter.take(now) {}
        ash.received();
        let _turn = s.ctx.reaction_lock.lock().await;
        let refused = tokio::time::timeout(std::time::Duration::from_millis(200), ash.send(react("👍"))).await;
        assert!(refused.is_ok(), "it waited for the lock");
        assert_eq!(errors(&ash.received()), ["you're reacting too fast; wait a moment"]);
    }

    #[tokio::test]
    async fn reacting_to_messages() {
        let s = server().await;
        add_emoji(&s.ctx, "parrot");
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        admin.send(say(general, "hello")).await;
        let message = s.ctx.db.history(general).await.unwrap()[0].id;
        let react = |emoji: &str, add| ClientMsg::React { channel: general, message, emoji: emoji.into(), add };
        let yes = |uid: &str, emoji: &str| (uid.to_owned(), emoji.to_owned(), true);
        admin.received();

        // Everyone who can see it is told, the reactor too; doing it twice is no change.
        ash.send(react("👍", true)).await;
        ash.send(react("👍", true)).await;
        assert_eq!(reacted(&misty.received()), [yes("ash", "👍")]);
        assert_eq!(reacted(&ash.received()), [yes("ash", "👍")]);
        // The server's own go by id, sent back under their name.
        misty.send(react("<:old_name:1>", true)).await;
        assert_eq!(reacted(&ash.received()), [yes("misty", "<:parrot:1>")]);
        // Only emoji.
        misty.send(react("lol", true)).await;
        misty.send(react("<:nope:99>", true)).await;
        let got = misty.received();
        assert_eq!(errors(&got).len(), 2);
        assert_eq!(reacted(&got), [yes("misty", "<:parrot:1>")]);

        // History has them, and says which are yours.
        ash.send(ClientMsg::FetchHistory { channel: general }).await;
        let history = ash.received().into_iter().find_map(|m| match m {
            ServerMsg::History { messages, .. } => Some(messages),
            _ => None,
        });
        let reactions = &history.unwrap()[0].reactions;
        assert_eq!(reactions.len(), 2);
        assert!(reactions[0].by("ash") && reactions[0].emoji == "👍");
        assert!(reactions[1].by("misty") && reactions[1].count == 1);

        // Taking one back.
        ash.send(react("👍", false)).await;
        ash.send(react("👍", false)).await;
        let taken_back = ("ash".to_owned(), "👍".to_owned(), false);
        assert_eq!(reacted(&admin.received()), [yes("ash", "👍"), yes("misty", "<:parrot:1>"), taken_back.clone()]);
        assert_eq!(reacted(&ash.received()), [taken_back]);

        // A read-only channel still takes new reactions.
        admin.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES)).await;
        ash.send(react("🔥", true)).await;
        assert_eq!(reacted(&ash.received()), [yes("ash", "🔥")]);

        // A channel you can't see is as good as missing.
        admin.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        ash.received();
        ash.send(react("<:parrot:1>", false)).await;
        assert_eq!(errors(&ash.received()), ["no such message"]);
        assert_eq!(reacted(&misty.received()).len(), 2, "👍 taken back, 🔥, then nothing");
    }

    #[tokio::test]
    async fn read_only_channels_and_per_channel_slow_mode_bypass() {
        let s = server().await;
        let general = general(&s.ctx);
        let posters = s.ctx.db.create_role("Posters", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut poster = Device::with_roles(&s.ctx, "poster", &[posters]).await;

        // Read-only for everyone but Posters.
        admin.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES)).await;
        admin.send(overwrite(general, posters, Permissions::SEND_MESSAGES, Permissions::NONE)).await;
        ash.send(say(general, "hi")).await;
        assert_eq!(errors(&ash.received()), ["you need the Send messages permission in #general to do that"]);
        // Nor do they show as typing there.
        let _ = poster.received();
        ash.send(ClientMsg::Typing { channel: general }).await;
        assert!(!poster.received().iter().any(|m| matches!(m, ServerMsg::Typing { .. })));
        poster.send(say(general, "news")).await;
        assert_eq!(texts(&ash.received()), ["news"]);

        // Slow mode, which Posters skip here (and only here).
        admin.send(slow_mode(&s.ctx, general, 60)).await;
        admin
            .send(overwrite(
                general,
                posters,
                Permissions::SEND_MESSAGES | Permissions::BYPASS_SLOW_MODE,
                Permissions::NONE,
            ))
            .await;
        let _ = poster.received();
        poster.send(say(general, "one")).await;
        poster.send(say(general, "two")).await;
        let got = poster.received();
        assert_eq!(texts(&got), ["one", "two"]);
        assert!(!got.iter().any(|m| matches!(m, ServerMsg::TextTooSoon { .. })));
        // Without the override they'd wait.
        admin.send(overwrite(general, posters, Permissions::SEND_MESSAGES, Permissions::NONE)).await;
        let _ = poster.received();
        poster.send(say(general, "three")).await;
        assert!(poster.received().iter().any(|m| matches!(m, ServerMsg::TextTooSoon { .. })));
    }

    #[tokio::test]
    async fn changing_overrides_needs_permission_rank_and_keeps_you_in() {
        let s = server().await;
        let general = general(&s.ctx);
        // Editors can edit channels and skip slow mode, but can't kick.
        let editors = s
            .ctx
            .db
            .create_role("Editors", None, Permissions::EDIT_CHANNELS | Permissions::BYPASS_SLOW_MODE, false, false)
            .await
            .unwrap();
        let low = s.ctx.db.create_role("Low", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        // Low is at 1, Editors at 2 (above it), Admin at 3.
        let mut editor = Device::with_roles(&s.ctx, "editor", &[editors]).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;

        ash.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES)).await;
        assert_eq!(errors(&ash.received()), ["you need the Edit channels permission to do that"]);

        // Not a role level with or above your own.
        editor.send(overwrite(general, editors, Permissions::NONE, Permissions::SEND_MESSAGES)).await;
        assert_eq!(errors(&editor.received()), ["the Editors role is ranked level with your highest role"]);
        // Not one you can't hide it from yourself with.
        editor.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        assert_eq!(errors(&editor.received()), ["that would hide #general from you"]);
        // Only permissions you have there: denied Bypass slow mode in #general, they can't hand it out.
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(overwrite(general, editors, Permissions::VIEW_CHANNELS, Permissions::BYPASS_SLOW_MODE)).await;
        assert!(errors(&admin.received()).is_empty());
        editor.send(overwrite(general, low, Permissions::BYPASS_SLOW_MODE, Permissions::NONE)).await;
        assert_eq!(errors(&editor.received()), ["you can't change Bypass slow mode here because you don't have it"]);
        // Hiding it from @everyone is fine with a role that still shows it to you.
        editor.send(overwrite(general, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        assert!(errors(&editor.received()).is_empty());
        // An edit changes only the bits it names, so one sent before the last is confirmed keeps it.
        let change = Permissions::SEND_MESSAGES;
        editor
            .send(ClientMsg::Admin(AdminAction::SetChannelOverwrite {
                channel: general,
                role: EVERYONE_ROLE,
                change,
                allow: Permissions::NONE,
                deny: change,
            }))
            .await;
        let everyone = s.ctx.db.channel(general).await.unwrap().unwrap().overwrite(EVERYONE_ROLE).unwrap();
        assert_eq!(everyone.deny, Permissions::VIEW_CHANNELS | Permissions::SEND_MESSAGES);
        // Bits that can't be overridden are dropped, not stored.
        editor
            .send(overwrite(general, low, Permissions::VIEW_CHANNELS | Permissions::EDIT_CHANNELS, Permissions::NONE))
            .await;
        assert!(errors(&editor.received()).is_empty());
        let low_ow = s.ctx.db.channel(general).await.unwrap().unwrap().overwrite(low).unwrap();
        assert_eq!(low_ow.allow, Permissions::VIEW_CHANNELS);
        // Clearing removes it.
        editor.send(overwrite(general, low, Permissions::NONE, Permissions::NONE)).await;
        assert!(s.ctx.db.channel(general).await.unwrap().unwrap().overwrite(low).is_none());
        // Hidden channels can't be edited by someone who can't see them.
        admin.send(overwrite(general, editors, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        assert!(errors(&admin.received()).is_empty());
        let _ = editor.received();
        editor.send(overwrite(general, low, Permissions::SEND_MESSAGES, Permissions::NONE)).await;
        assert_eq!(errors(&editor.received()), ["no such channel"]);
    }

    #[tokio::test]
    async fn hiding_a_voice_channel_takes_people_out_of_it() {
        let s = server().await;
        let lounge = named(&s.ctx, "Lounge");
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        admin.send(ClientMsg::JoinVoice { channel: lounge }).await;
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, Some(lounge));

        // No connecting: out of voice, but it's still listed.
        admin.send(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::CONNECT_VOICE)).await;
        assert_eq!(s.ctx.hub.user(ash.session()).unwrap().voice_channel, None);
        assert_eq!(s.ctx.hub.user(admin.session()).unwrap().voice_channel, Some(lounge));
        let _ = ash.received();
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        assert_eq!(errors(&ash.received()), ["you need the Connect to voice permission in #Lounge to do that"]);

        // Hidden: no joining at all, and it's gone from their list.
        admin.send(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        let got = ash.received();
        assert!(!last_list(&got).unwrap().contains(&"Lounge".to_owned()));
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        assert_eq!(errors(&ash.received()), ["not a voice channel"]);
    }

    fn sounds_played(msgs: &[ServerMsg]) -> Vec<(SessionId, sound::SoundId)> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::SoundPlayed { session, sound } => Some((*session, *sound)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn sounds_play_to_the_voice_channel_and_can_be_your_entry_sound() {
        let s = server().await;
        let lounge = named(&s.ctx, "Lounge");
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;

        // Adding needs Manage soundboard, and a real clip.
        let clip = sound::pack([&[31u8 << 3, 1, 2][..]; 10]);
        let add = |clip: Vec<u8>| ClientMsg::Admin(AdminAction::AddSound { name: " air horn ".into(), clip });
        ash.send(add(clip.clone())).await;
        assert_eq!(errors(&ash.received()), ["you need the Manage soundboard permission to do that"]);
        admin.send(add(b"RIFF....WAVE".to_vec())).await;
        assert_eq!(errors(&admin.received()).len(), 1);
        admin.send(add(clip.clone())).await;
        let sounds = s.ctx.config().sounds();
        assert_eq!(sounds.len(), 1, "{:?}", admin.received());
        let (horn, hash) = (sounds[0].id, sounds[0].clip);
        assert_eq!(sounds[0].name, "air horn");
        assert!(ash.received().iter().any(|m| matches!(m, ServerMsg::ServerUpdated(i) if i.sounds == sounds)));

        // Anyone can fetch a listed clip, and nothing else from the store.
        ash.send(ClientMsg::FetchSound { hash }).await;
        assert_eq!(ash.received(), [ServerMsg::SoundClip { hash, bytes: Some(clip.clone()) }]);
        ash.send(ClientMsg::FetchSound { hash: [7; 32] }).await;
        assert_eq!(ash.received(), [ServerMsg::SoundClip { hash: [7; 32], bytes: None }]);

        // Playing goes to everyone in your voice channel, you included, and nobody else.
        ash.send(ClientMsg::PlaySound { sound: horn }).await;
        assert_eq!(errors(&ash.received()), ["join a voice channel to play sounds"]);
        ash.send(ClientMsg::JoinVoice { channel: lounge }).await;
        admin.send(ClientMsg::JoinVoice { channel: lounge }).await;
        let _ = (ash.received(), admin.received(), misty.received());
        ash.send(ClientMsg::PlaySound { sound: horn }).await;
        assert_eq!(sounds_played(&ash.received()), [(ash.session(), horn)]);
        assert_eq!(sounds_played(&admin.received()), [(ash.session(), horn)]);
        assert!(misty.received().is_empty());
        // Again within the cooldown: dropped without a word.
        ash.send(ClientMsg::PlaySound { sound: horn }).await;
        assert!(ash.received().is_empty() && admin.received().is_empty());

        // Self-muted is fine, deafened isn't, and neither is no Speak in the channel.
        ash.send(ClientMsg::SetVoiceState { self_mute: true, self_deaf: true }).await;
        let _ = (ash.received(), admin.received());
        ash.client.last_sound = None;
        ash.send(ClientMsg::PlaySound { sound: horn }).await;
        assert_eq!(errors(&ash.received()), ["you can't play sounds while deafened or muted by a moderator"]);
        ash.send(ClientMsg::SetVoiceState { self_mute: true, self_deaf: false }).await;
        admin.send(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::SPEAK)).await;
        let _ = (ash.received(), admin.received());
        ash.send(ClientMsg::PlaySound { sound: horn }).await;
        assert_eq!(errors(&ash.received()), ["you need the Speak permission in #Lounge to do that"]);
        assert!(sounds_played(&admin.received()).is_empty());
        admin.send(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::NONE)).await;
        let _ = (ash.received(), admin.received());
        ash.send(ClientMsg::PlaySound { sound: horn }).await;
        assert_eq!(sounds_played(&admin.received()), [(ash.session(), horn)]);

        // The entry sound is saved with the identity and shown to everyone.
        misty.send(ClientMsg::SetEntrySound { sound: Some(horn + 1) }).await;
        assert_eq!(errors(&misty.received()), ["no such sound"]);
        misty.send(ClientMsg::SetEntrySound { sound: Some(horn) }).await;
        assert_eq!(s.ctx.db.entry_sound("misty").await.unwrap(), Some(horn));
        assert_eq!(s.ctx.hub.user(misty.session()).unwrap().entry_sound, Some(horn));
        assert!(admin.received().iter().any(
            |m| matches!(m, ServerMsg::UserUpdated(u) if u.session == misty.session() && u.entry_sound == Some(horn))
        ));

        // Deleted: gone from the list and can't be played; ids aren't reused.
        admin.send(ClientMsg::Admin(AdminAction::DeleteSound { sound: horn })).await;
        assert!(s.ctx.config().sounds().is_empty());
        ash.client.last_sound = None;
        ash.send(ClientMsg::PlaySound { sound: horn }).await;
        assert_eq!(errors(&ash.received()), ["no such sound"]);
        admin.send(add(clip)).await;
        assert!(s.ctx.config().sounds()[0].id > horn);
    }

    const NO_EMOJI: &str = "you need the Manage emojis permission to do that";
    const NO_SOUNDS: &str = "you need the Manage soundboard permission to do that";

    fn add_sound() -> ClientMsg {
        let clip = sound::pack([&[31u8 << 3, 1, 2][..]; 10]);
        ClientMsg::Admin(AdminAction::AddSound { name: "horn".into(), clip })
    }

    /// Whether `d` may manage emoji, and sounds. Adding, renaming and deleting are each tried on a
    /// server with one of both, and all have to go the same way: done, or refused and unchanged.
    async fn manages(ctx: &Ctx, d: &mut Device) -> (bool, bool) {
        ctx.db.put_image(&[0xAB; 32], b"pixels").await.unwrap();
        let ClientMsg::Admin(add_sound) = add_sound() else { unreachable!() };
        let actions = [
            AdminAction::AddEmoji { name: "new".into(), image: [0xAB; 32] },
            AdminAction::RenameEmoji { from: "old".into(), to: "newer".into() },
            AdminAction::DeleteEmoji { name: "old".into() },
            add_sound,
            AdminAction::RenameSound { sound: 1, name: "newer".into() },
            AdminAction::DeleteSound { sound: 1 },
        ];
        let mut done = Vec::new();
        for (i, action) in actions.into_iter().enumerate() {
            let hash = "ab".repeat(32);
            let before = ctx
                .update_config(|c| {
                    c.emoji = [("old".to_owned(), crate::config::Emoji { id: 1, image: hash.clone() })].into();
                    c.sounds = vec![crate::config::SoundEntry { id: 1, name: "old".into(), clip: hash }];
                })
                .unwrap();
            d.received();
            d.send(ClientMsg::Admin(action)).await;
            let errors = errors(&d.received());
            let changed = ctx.config().server_info() != before;
            if !changed {
                assert_eq!(errors, [if i < 3 { NO_EMOJI } else { NO_SOUNDS }], "action {i}");
            }
            assert_eq!(changed, errors.is_empty(), "action {i}: {errors:?}");
            done.push(changed);
        }
        let (emoji, sounds) = done.split_at(3);
        assert!(emoji.iter().all(|x| *x == emoji[0]) && sounds.iter().all(|x| *x == sounds[0]), "{done:?}");
        (emoji[0], sounds[0])
    }

    fn save_role(role: RoleId, permissions: Permissions) -> ClientMsg {
        ClientMsg::Admin(AdminAction::UpdateRole {
            role,
            name: "Keepers".into(),
            color: None,
            permissions,
            hoist: false,
            mentionable: false,
            icon: None,
            color_end: None,
        })
    }

    fn stored(ctx: &Ctx, role: RoleId) -> Permissions {
        ctx.roles().iter().find(|r| r.id == role).unwrap().permissions
    }

    #[tokio::test]
    async fn emoji_and_sounds_have_a_permission_each() {
        use Permissions as P;
        let mut s = server().await;
        let keepers = s.ctx.db.create_role("Keepers", None, P::NONE, false, false).await.unwrap();
        let others = s.ctx.db.create_role("Others", None, P::MANAGE_SOUNDBOARD, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[keepers]).await;
        assert_eq!(manages(&s.ctx, &mut admin).await, (true, true));
        for (perms, may) in [
            (P::NONE, (false, false)),
            (P::MANAGE_EMOJI, (true, false)),
            (P::MANAGE_SOUNDBOARD, (false, true)),
            (P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD, (true, true)),
            (P::SERVER_MANAGEMENT, (true, true)),
            (P::ALL.difference(P::ADMINISTRATOR | P::SERVER_MANAGEMENT | P::MANAGE_SOUNDBOARD), (true, false)),
            // Taken away again while they're connected.
            (P::MANAGE_EMOJI, (true, false)),
        ] {
            admin.send(save_role(keepers, perms)).await;
            assert_eq!(errors(&admin.received()), Vec::<String>::new());
            assert_eq!(manages(&s.ctx, &mut ash).await, may, "{perms:?}");
        }
        // One from each of two roles.
        let mut bo = Device::with_roles(&s.ctx, "bo", &[keepers, others]).await;
        assert_eq!(manages(&s.ctx, &mut bo).await, (true, true));
        // From @everyone, as for any other.
        admin.send(everyone_may(P::DEFAULT_EVERYONE | P::MANAGE_SOUNDBOARD)).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        assert_eq!(manages(&s.ctx, &mut misty).await, (false, true));

        s.restart().await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[keepers]).await;
        assert_eq!(manages(&s.ctx, &mut ash).await, (true, true), "with what @everyone has");
        assert_eq!(stored(&s.ctx, keepers), P::MANAGE_EMOJI);
    }

    /// The permission counts when the change is made, not when it was asked for.
    #[tokio::test]
    async fn losing_the_permission_stops_a_change_on_its_way() {
        use Permissions as P;
        let s = server().await;
        let both = P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD;
        let keepers = s.ctx.db.create_role("Keepers", None, both, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[keepers]).await;

        // A role change is being made as the sound comes in.
        let guard = s.ctx.role_lock.lock().await;
        let adding = tokio::spawn(async move {
            ash.send(add_sound()).await;
            ash
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let old = s.ctx.roles().iter().find(|r| r.id == keepers).cloned().unwrap();
        s.ctx.db.update_role(&Role { permissions: P::MANAGE_EMOJI, ..old }).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        drop(guard);
        let mut ash = adding.await.unwrap();
        assert_eq!(errors(&ash.received()), [NO_SOUNDS]);
        assert!(s.ctx.config().sounds.is_empty());

        // An emoji whose picture is still to come.
        let (hash, bytes) = crate::role_icons::tests::picture(0);
        ash.send(ClientMsg::Admin(AdminAction::AddEmoji { name: "dot".into(), image: hash })).await;
        assert_eq!(ash.received(), [ServerMsg::NeedImage { hash }]);
        admin.send(save_role(keepers, P::MANAGE_SOUNDBOARD)).await;
        ash.received();
        let mut ready = VecDeque::new();
        ash.client.handle(ClientMsg::UploadImage { bytes }, &mut ready).await.unwrap();
        assert_eq!(ready.len(), 1);
        ash.send(ready.pop_front().unwrap()).await;
        assert_eq!(errors(&ash.received()), [NO_EMOJI]);
        assert!(s.ctx.config().emoji.is_empty());
    }

    #[tokio::test]
    async fn a_late_picture_doesnt_undo_a_newer_change() {
        let s = server().await;
        let (hash, bytes) = crate::role_icons::tests::picture(0);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let profile = |nickname: &str, avatar| ClientMsg::SetProfile {
            nickname: nickname.into(),
            avatar,
            profile: Default::default(),
        };
        let server = |name: &str, icon| {
            let (name, motd, min_security_level) = (name.into(), String::new(), 0);
            ClientMsg::Admin(AdminAction::UpdateServer { name, motd, icon, min_security_level })
        };
        admin.send(profile("old", Some(hash))).await;
        admin.send(server("Old", Some(hash))).await;
        admin.send(profile("new", None)).await;
        admin.send(server("New", None)).await;
        admin.send(ClientMsg::UploadImage { bytes }).await;

        let me = admin.client.me().unwrap();
        assert_eq!((me.nickname.as_str(), me.avatar), ("new", None));
        let config = s.ctx.config();
        assert_eq!((config.name.as_str(), &config.icon), ("New", &None));
    }

    #[tokio::test]
    async fn manage_soundboard_is_only_given_by_those_who_have_it() {
        use Permissions as P;
        let s = server().await;
        let role = |name: &'static str, perms| s.ctx.db.create_role(name, None, perms, false, false);
        // Each goes in below the ones before it.
        let peers = role("Peers", P::NONE).await.unwrap();
        let managers = role("Managers", P::MANAGE_ROLES | P::MANAGE_EMOJI).await.unwrap();
        let keepers = role("Keepers", P::NONE).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[managers]).await;
        let refused = |label: &str| vec![format!("you can't grant the {label} permission because you don't have it")];

        ash.send(save_role(keepers, P::MANAGE_EMOJI)).await;
        assert_eq!(errors(&ash.received()), Vec::<String>::new());
        ash.send(save_role(keepers, P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD)).await;
        assert_eq!(errors(&ash.received()), refused("Manage soundboard"));
        ash.send(save_role(keepers, P::SERVER_MANAGEMENT)).await;
        assert_eq!(errors(&ash.received()), refused("Server management"));
        assert_eq!(stored(&s.ctx, keepers), P::MANAGE_EMOJI);

        admin.send(save_role(managers, P::MANAGE_ROLES | P::MANAGE_SOUNDBOARD)).await;
        ash.received();
        ash.send(save_role(keepers, P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD)).await;
        assert_eq!(errors(&ash.received()), Vec::<String>::new());
        assert_eq!(stored(&s.ctx, keepers), P::MANAGE_EMOJI | P::MANAGE_SOUNDBOARD);
        // Not on a role ranked with or above theirs, though they have it to give. (Saving one here
        // also names it Keepers.)
        for (role, name, how) in
            [(managers, "Keepers", "level with your highest role"), (peers, "Peers", "above yours")]
        {
            let before = stored(&s.ctx, role);
            ash.send(save_role(role, P::MANAGE_SOUNDBOARD)).await;
            assert_eq!(errors(&ash.received()), [format!("the {name} role is ranked {how}")]);
            assert_eq!(stored(&s.ctx, role), before);
        }
    }

    /// An app from before the split doesn't show Manage soundboard, so nothing it sends changes it.
    #[tokio::test]
    async fn older_apps_leave_manage_soundboard_as_it_is() {
        use Permissions as P;
        let s = server().await;
        let keepers = s.ctx.db.create_role("Keepers", None, P::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut old = Device::connect(&s.ctx, "elder", true).await;
        old.client.version = MANAGE_SOUNDBOARD_SINCE - 1;
        let told = "The Manage emoji and sounds switch now changes only emoji management. Update Fireside to change \
                    Manage soundboard separately.";
        let (emoji, sounds, kick) = (P::MANAGE_EMOJI, P::MANAGE_SOUNDBOARD, P::KICK_MEMBERS);
        for (had, sent, kept, says) in [
            // Not dropped by one that doesn't send it, nor granted by one that still does.
            (sounds, kick, kick | sounds, None),
            (kick, sounds, P::NONE, None),
            (sounds, sounds | kick, sounds | kick, None),
            // Its Manage emoji and sounds is only Manage emojis here, which it's told.
            (emoji | sounds, P::NONE, sounds, Some(told)),
            (emoji | sounds, sounds, sounds, Some(told)),
            (P::NONE, emoji, emoji, Some(told)),
            // The group still gives everything under it.
            (P::NONE, P::SERVER_MANAGEMENT, P::SERVER_MANAGEMENT, None),
        ] {
            admin.send(save_role(keepers, had)).await;
            assert_eq!(stored(&s.ctx, keepers), had);
            old.received();
            old.send(save_role(keepers, sent)).await;
            assert_eq!(stored(&s.ctx, keepers), kept, "{had:?} saved as {sent:?}");
            assert_eq!(errors(&old.received()), Vec::from_iter(says), "{had:?} saved as {sent:?}");
        }

        let create = |permissions| {
            ClientMsg::Admin(AdminAction::CreateRole {
                name: "Made".into(),
                color: None,
                permissions,
                hoist: false,
                mentionable: false,
            })
        };
        let made =
            |ctx: &Ctx| ctx.roles().iter().filter(|r| r.name == "Made").map(|r| r.permissions).collect::<Vec<_>>();
        old.send(create(emoji | sounds)).await;
        assert_eq!(made(&s.ctx), [emoji]);
        // The rest goes by the same rules: someone with only emoji manages only those.
        admin.send(save_role(keepers, emoji)).await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[keepers]).await;
        ash.client.version = MANAGE_SOUNDBOARD_SINCE - 1;
        assert_eq!(manages(&s.ctx, &mut ash).await, (true, false));
    }

    /// Nor can it show Manage webhooks before that was there, so saving a role leaves that alone.
    #[tokio::test]
    async fn an_older_app_leaves_manage_webhooks_as_it_was() {
        use Permissions as P;
        let s = server().await;
        let (hooks, kick) = (P::MANAGE_WEBHOOKS, P::KICK_MEMBERS);
        let role = s.ctx.db.create_role("Keepers", None, hooks, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        for (version, kept) in [(integration::SINCE - 1, kick | hooks), (integration::SINCE, kick)] {
            admin.client.version = version;
            admin.send(save_role(role, kick)).await;
            assert_eq!(stored(&s.ctx, role), kept, "{version}");
        }
    }

    /// Senders in the last video stream list a device was sent.
    fn last_shares(msgs: &[ServerMsg]) -> Option<Vec<SessionId>> {
        msgs.iter().rev().find_map(|m| match m {
            ServerMsg::VideoStreams(list) => Some(list.iter().map(|s| s.session).collect()),
            _ => None,
        })
    }

    #[tokio::test]
    async fn shares_in_channels_you_cant_see_stay_off_your_list() {
        use fireside_proto::video::{SCREEN_STREAM, ShareRequest, ShareSource};

        let s = server().await;
        let lounge = named(&s.ctx, "Lounge");
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        admin.send(ClientMsg::JoinVoice { channel: lounge }).await;
        let request =
            ShareRequest { source: ShareSource::Screen, width: 1280, height: 720, fps: 30, sound: false, av1: false };
        s.ctx.video.start_unlinked(&s.ctx, (admin.session(), SCREEN_STREAM), request).unwrap();
        assert_eq!(last_shares(&ash.received()), Some(vec![admin.session()]));

        // Hidden from @everyone: the share goes from ash's list, but not the admin's.
        admin.send(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        assert_eq!(last_shares(&ash.received()), Some(vec![]));
        assert_eq!(last_shares(&admin.received()), Some(vec![admin.session()]));
        // Nor does a later announcement (or a fresh sign-in) show it.
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        s.ctx.video.announce_to(&s.ctx, Some("bo"));
        assert_eq!(last_shares(&bo.received()), Some(vec![]));
        admin.send(ClientMsg::StopVideo { stream: SCREEN_STREAM }).await;
        s.ctx.video.start_unlinked(&s.ctx, (admin.session(), SCREEN_STREAM), request).unwrap();
        assert!(ash.received().iter().all(|m| !matches!(m, ServerMsg::VideoStreams(l) if !l.is_empty())));

        // Shown again: back on the list.
        admin.send(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::NONE)).await;
        assert_eq!(last_shares(&ash.received()), Some(vec![admin.session()]));
    }

    /// What a device was last told about `session`, if anything: `Some(None)` gone from view,
    /// otherwise in view with that voice channel.
    #[allow(clippy::option_option)]
    fn last_seen_of(msgs: &[ServerMsg], session: SessionId) -> Option<Option<Option<ChannelId>>> {
        msgs.iter().rev().find_map(|m| match m {
            ServerMsg::UserJoined(u) | ServerMsg::UserUpdated(u) if u.session == session => Some(Some(u.voice_channel)),
            ServerMsg::UserLeft { session: gone } if *gone == session => Some(None),
            _ => None,
        })
    }

    #[tokio::test]
    async fn people_in_voice_channels_you_cant_see_show_without_them() {
        use fireside_proto::Presence;
        let s = server().await;
        let den = s.ctx.db.create_channel("Den", ChannelKind::Voice, None).await.unwrap();
        let mods = s.ctx.db.create_role("Mods", None, Permissions::NONE, false, false).await.unwrap();
        let outsiders = s.ctx.db.create_role("Outsiders", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(overwrite(den, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        admin.send(overwrite(den, mods, Permissions::VIEW_CHANNELS, Permissions::NONE)).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut mo = Device::with_roles(&s.ctx, "mo", &[mods]).await;
        mo.send(ClientMsg::JoinVoice { channel: den }).await;
        let got = ash.received();
        assert_eq!(last_seen_of(&got, mo.session()), Some(Some(None)), "in view, but not in Den");
        assert!(!got.iter().any(
            |m| matches!(m, ServerMsg::UserJoined(u) | ServerMsg::UserUpdated(u) if u.voice_channel == Some(den))
        ));

        // Invisible: being in voice doesn't show them to someone who can't see the channel.
        mo.send(ClientMsg::SetPresence { presence: Presence::Invisible }).await;
        assert_eq!(last_seen_of(&ash.received(), mo.session()), Some(None));
        assert!(!s.ctx.hub.users_visible_to("ash").iter().any(|u| u.uid == "mo"));
        assert!(!s.ctx.hub.seen_online("mo"));
        let admin_view = s.ctx.hub.users_visible_to("admin");
        assert_eq!(admin_view.iter().find(|u| u.uid == "mo").unwrap().voice_channel, Some(den));

        // Given the role, ash sees them there; without it again, not.
        let grant = |granted| ClientMsg::Admin(AdminAction::SetMemberRole { uid: "ash".into(), role: mods, granted });
        admin.send(grant(true)).await;
        assert_eq!(last_seen_of(&ash.received(), mo.session()), Some(Some(Some(den))));
        admin.send(grant(false)).await;
        assert_eq!(last_seen_of(&ash.received(), mo.session()), Some(None));

        // Opened to everyone: they come into view, in Den.
        admin.send(overwrite(den, EVERYONE_ROLE, Permissions::NONE, Permissions::NONE)).await;
        assert_eq!(last_seen_of(&ash.received(), mo.session()), Some(Some(Some(den))));
        assert!(s.ctx.hub.seen_online("mo"));
        // Unless someone connected can't see Den: then they aren't seen online by everyone.
        admin.send(overwrite(den, outsiders, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        let _bo = Device::with_roles(&s.ctx, "bo", &[outsiders]).await;
        assert!(!s.ctx.hub.seen_online("mo"));
    }

    #[tokio::test]
    async fn moving_a_channel_counts_only_the_channels_you_see() {
        let s = server().await;
        let general = general(&s.ctx);
        let text = s.ctx.db.channel(general).await.unwrap().unwrap().category;
        let hidden = s.ctx.db.create_channel("hidden", ChannelKind::Text, text).await.unwrap();
        let rules = s.ctx.db.create_channel("rules", ChannelKind::Text, text).await.unwrap();
        let arrangers =
            s.ctx.db.create_role("Arrangers", None, Permissions::ARRANGE_CHANNELS, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(overwrite(hidden, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS)).await;
        let mut arranger = Device::with_roles(&s.ctx, "arranger", &[arrangers]).await;
        // They see general, rules. Putting rules first lands it before general, not before hidden.
        arranger.send(ClientMsg::Admin(AdminAction::MoveChannel { channel: rules, category: text, index: 0 })).await;
        assert!(errors(&arranger.received()).is_empty());
        let order: Vec<String> =
            s.ctx.channels().iter().filter(|c| c.category == text).map(|c| c.name.clone()).collect();
        assert_eq!(order, ["rules", "general", "hidden"]);
        // Past the end of what they see goes to the very end.
        arranger.send(ClientMsg::Admin(AdminAction::MoveChannel { channel: rules, category: text, index: 1 })).await;
        let order: Vec<String> =
            s.ctx.channels().iter().filter(|c| c.category == text).map(|c| c.name.clone()).collect();
        assert_eq!(order, ["general", "hidden", "rules"]);
        // Channels they can't see can't be moved.
        arranger.send(ClientMsg::Admin(AdminAction::MoveChannel { channel: hidden, category: text, index: 0 })).await;
        assert_eq!(errors(&arranger.received()), ["no such channel"]);
    }

    /// Runs `device`'s side of a connection as the handshake leaves it: its requests come from the
    /// returned stream, and its queue goes unread unless the test reads it.
    fn serve(
        device: Device,
    ) -> (tokio::io::DuplexStream, Sender, outbox::Receiver, tokio::task::JoinHandle<anyhow::Result<()>>) {
        let Device { mut client, rx } = device;
        let (stream, mut requests) = tokio::io::duplex(64 * 1024);
        let queue = client.tx.clone();
        let served = tokio::spawn(async move { client.run(&mut requests, None).await });
        (stream, queue, rx, served)
    }

    const SOON: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn a_client_that_never_reads_is_cut_off_at_the_bound() {
        let s = server().await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        // Ash is connected and idle: nothing sent, and nothing read.
        let (_stream, queue, unread, served) = serve(Device::connect(&s.ctx, "ash", false).await);
        misty.received();

        // Everyone else carries on. Misty reads what she's sent; Ash's pile up.
        let big = ServerMsg::Image { hash: [0; 32], bytes: vec![0; MAX_IMAGE_BYTES] };
        let mut sent = 0;
        while !queue.has_overflowed() {
            s.ctx.hub.broadcast(&big);
            assert_eq!(misty.received(), std::slice::from_ref(&big));
            sent += 1;
            assert!(sent <= outbox::MAX_QUEUED_BYTES / MAX_IMAGE_BYTES, "never cut off");
        }
        // What's held for Ash stops at the bound, and nothing more is added.
        assert_eq!(unread.len(), sent - 1);
        assert!(queue.queued_bytes() <= outbox::MAX_QUEUED_BYTES);
        s.ctx.hub.broadcast(&big);
        assert_eq!(unread.len(), sent - 1);
        // Its connection is ended for the handshake to close.
        let ended = timeout(SOON, served).await.expect("the session ends").unwrap();
        assert_eq!(ended.unwrap_err().to_string(), "outbound queue overflowed");
        // Whoever reads isn't touched.
        assert_eq!(misty.received(), [big]);
        assert!(!misty.client.tx.has_overflowed());
    }

    /// Waits until an answer is ready for the client, which hasn't read it.
    async fn first_answer(rx: &outbox::Receiver) {
        let ready = async {
            while rx.len() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(SOON, ready).await.expect("an answer");
    }

    #[tokio::test]
    async fn a_flood_of_requests_waits_for_the_client_to_read_the_answers() {
        let s = server().await;
        // An image as big as they come, asked for over and over without reading any of it.
        let mut bytes = b"GIF89a".to_vec();
        bytes.resize(MAX_IMAGE_BYTES, 0);
        let hash = image::hash(&bytes);
        s.ctx.db.put_image(&hash, &bytes).await.unwrap();
        let (mut stream, queue, mut rx, served) = serve(Device::connect(&s.ctx, "ash", false).await);
        // Twice what the queue holds, were they all answered.
        let asked = 2 * outbox::MAX_QUEUED_BYTES / MAX_IMAGE_BYTES;
        for _ in 0..asked {
            write_frame(&mut stream, &ClientMsg::FetchImage { hash }).await.unwrap();
        }

        // One answer is held for it to read, and no more.
        first_answer(&rx).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!((rx.len(), queue.queued_bytes()), (1, 0));
        assert!(!served.is_finished() && !queue.has_overflowed());

        // Reading lets the rest through, still one at a time.
        for n in 0..asked {
            assert!(rx.len() <= 1, "{} held", rx.len());
            let answer = timeout(SOON, rx.recv()).await.unwrap_or_else(|_| panic!("answer {n} never came"));
            assert!(matches!(answer, Some(ServerMsg::Image { hash: h, .. }) if h == hash));
        }
        drop(stream);
        timeout(SOON, served).await.expect("the session ends").unwrap().unwrap();
        assert_eq!(rx.len(), 0);
        assert!(!queue.has_overflowed());
    }

    #[tokio::test]
    async fn what_follows_a_burst_of_image_fetches_doesnt_wait_for_them() {
        let s = server().await;
        let general = general(&s.ctx);
        let mut bytes = b"GIF89a".to_vec();
        bytes.resize(MAX_IMAGE_BYTES, 0);
        let hash = image::hash(&bytes);
        s.ctx.db.put_image(&hash, &bytes).await.unwrap();
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let (mut stream, queue, mut rx, _served) = serve(Device::connect(&s.ctx, "ash", false).await);
        misty.received();

        // More pictures than Ash's link has taken yet (nothing reads them here), and once it's
        // behind on those a sound clip, then a message.
        for _ in 0..8 {
            write_frame(&mut stream, &ClientMsg::FetchImage { hash }).await.unwrap();
        }
        first_answer(&rx).await;
        write_frame(&mut stream, &ClientMsg::FetchSound { hash: [7; 32] }).await.unwrap();
        write_frame(&mut stream, &say(general, "still here")).await.unwrap();

        // The message is out while the pictures still wait their turn.
        let heard = async {
            loop {
                if texts(&misty.received()) == ["still here"] {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(SOON, heard).await.expect("the message is passed on");
        // Ash's own copy goes ahead of every picture, also the one that's ready. The rest wait.
        assert_eq!(rx.len(), 2, "the message and a picture");
        assert!(matches!(rx.recv().await, Some(ServerMsg::Text(_))));
        let (mut pictures, mut clips) = (0, 0);
        while pictures + clips < 9 {
            match timeout(SOON, rx.recv()).await.expect("the rest").unwrap() {
                ServerMsg::Image { .. } => pictures += 1,
                ServerMsg::SoundClip { .. } => clips += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!((pictures, clips), (8, 1));
        assert!(!queue.has_overflowed());
    }

    fn file(n: u64) -> Stored {
        Stored::File(AttachmentId([1; 16]), n)
    }

    /// The ranks of the next `count` answers, with `refill` asking for more before each.
    fn order(waiting: &mut Waiting, count: usize, mut refill: impl FnMut(&mut Waiting)) -> Vec<usize> {
        let now = Instant::now();
        let mut next = || {
            refill(waiting);
            waiting.pop(now).map(Stored::rank)
        };
        (0..count).map_while(|_| next()).collect()
    }

    #[test]
    fn a_file_goes_before_the_pictures_and_clips_asked_for_earlier() {
        let mut waiting = Waiting::default();
        let now = Instant::now();
        for n in 0..10 {
            waiting.push((Stored::Sound([n; 32]), now));
            waiting.push((Stored::Image([n; 32]), now));
        }
        for n in 0..5 {
            waiting.push((file(n), now));
        }
        // One of each of the others at most, while the file is on its way.
        assert_eq!(order(&mut waiting, 7, |_| {}), [0, 0, 0, 0, 1, 2, 0]);
        // Nothing is left out, and each kind is in the order it was asked for.
        let mut rest = Vec::new();
        while let Some(fetch) = waiting.pop(now) {
            rest.push(fetch);
        }
        let of = |rank| rest.iter().filter(move |f| f.rank() == rank);
        assert!(of(1).map(|f| if let Stored::Image(h) = f { h[0] } else { 0 }).eq(1..10));
        assert!(of(2).map(|f| if let Stored::Sound(h) = f { h[0] } else { 0 }).eq(1..10));
        assert_eq!(rest.len(), 18);
    }

    #[test]
    fn no_kind_waits_forever_for_another() {
        // More of every kind is always there.
        let mut waiting = Waiting::default();
        let now = Instant::now();
        let got = order(&mut waiting, 500, |waiting| {
            waiting.push((file(0), now));
            waiting.push((Stored::Image([0; 32]), now));
            waiting.push((Stored::Sound([0; 32]), now));
        });
        let share = [0, 1, 2].map(|rank| got.iter().filter(|r| **r == rank).count());
        assert_eq!(share.iter().sum::<usize>(), 500);
        assert!(share[0] >= 290 && share[1] >= 95 && share[2] >= 95, "{share:?}");
        for rank in 0..3 {
            let turns: Vec<usize> = (0..500).filter(|n| got[*n] == rank).collect();
            assert!(turns.windows(2).all(|w| w[1] - w[0] <= PATIENCE + 2), "{rank}: {got:?}");
        }
    }

    #[test]
    fn one_whose_turn_hasnt_come_holds_up_nothing_else() {
        let mut waiting = Waiting::default();
        let now = Instant::now();
        let later = now + Duration::from_secs(5);
        waiting.push((file(0), later));
        waiting.push((Stored::Sound([1; 32]), now));
        assert_eq!(waiting.next_turn(), Some(now));
        assert_eq!(waiting.pop(now).map(Stored::rank), Some(2));
        assert_eq!(waiting.next_turn(), Some(later));
        assert!(waiting.pop(now).is_none());
        assert_eq!(waiting.pop(later).map(Stored::rank), Some(0));
        assert_eq!(waiting.next_turn(), None);
    }

    #[tokio::test]
    async fn a_connection_that_closes_leaves_its_fetches_but_not_what_it_said() {
        let s = server().await;
        let general = general(&s.ctx);
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let (mut stream, _queue, rx, served) = serve(Device::connect(&s.ctx, "ash", false).await);
        misty.received();
        for n in 0..50 {
            write_frame(&mut stream, &ClientMsg::FetchImage { hash: [n; 32] }).await.unwrap();
        }
        first_answer(&rx).await;
        // The connection goes in the middle of them, and its writer with it.
        drop(rx);
        write_frame(&mut stream, &say(general, "goodbye")).await.unwrap();
        drop(stream);
        timeout(SOON, served).await.expect("the session ends").unwrap().unwrap();
        assert_eq!(texts(&misty.received()), ["goodbye"]);
    }

    #[tokio::test]
    async fn a_request_with_a_big_answer_waits_while_the_client_is_behind() {
        let s = server().await;
        let (mut stream, queue, mut rx, _served) = serve(Device::connect(&s.ctx, "ash", false).await);
        // Three pictures Ash hasn't read yet are more than the mark.
        let big = ServerMsg::Image { hash: [0; 32], bytes: vec![0; MAX_IMAGE_BYTES] };
        for _ in 0..3 {
            s.ctx.hub.broadcast(&big);
        }
        assert!(queue.queued_bytes() > outbox::BEHIND_BYTES);
        write_frame(&mut stream, &ClientMsg::FetchUser { uid: "nobody".into() }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(rx.len(), 3);

        // It's answered once enough of them are read.
        for _ in 0..3 {
            assert_eq!(rx.recv().await.as_ref(), Some(&big));
        }
        let answer = timeout(SOON, rx.recv()).await.expect("answered once caught up");
        assert_eq!(answer, Some(ServerMsg::UserUnknown { uid: "nobody".into() }));
    }

    #[tokio::test]
    async fn an_image_fetch_past_the_allowance_waits_for_its_turn() {
        let s = server().await;
        let (tx, mut rx) = outbox::channel();
        let (stored, fetches) = mpsc::channel(4);
        let sent = tokio::spawn(send_stored(s.ctx.clone(), 0, tx, None, fetches));
        let turn = Instant::now() + Duration::from_millis(400);
        stored.send((Stored::Image([1; 32]), turn)).await.unwrap();

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(rx.len(), 0);
        let answer = timeout(SOON, rx.recv()).await.expect("answered at its turn");
        assert_eq!(answer, Some(ServerMsg::ImageUnavailable { hash: [1; 32] }));
        assert!(Instant::now() >= turn);
        sent.abort();
    }

    #[tokio::test]
    async fn only_so_many_fetches_wait_for_their_turn() {
        let s = server().await;
        let (tx, rx) = outbox::channel();
        let (stored, fetches) = mpsc::channel(4);
        let sent = tokio::spawn(send_stored(s.ctx.clone(), 0, tx, None, fetches));
        let turn = Instant::now() + Duration::from_secs(60);
        let mut taken = 0;
        while timeout(Duration::from_millis(200), stored.send((Stored::Image([1; 32]), turn))).await.is_ok() {
            taken += 1;
            assert!(taken <= MAX_WAITING + 4, "no end to them");
        }
        assert_eq!(taken, MAX_WAITING + 4);
        // None of it is kept for a connection that closes.
        drop((rx, stored));
        timeout(SOON, sent).await.expect("it ends").unwrap();
    }

    #[tokio::test]
    async fn an_image_that_cant_be_read_goes_without() {
        let s = server().await;
        let (tx, mut rx) = outbox::channel();
        let (stored, fetches) = mpsc::channel(4);
        let sent = tokio::spawn(send_stored(s.ctx.clone(), 0, tx, None, fetches));
        s.ctx.db.pool.close().await;
        for hash in [[1; 32], [2; 32]] {
            stored.send((Stored::Image(hash), Instant::now())).await.unwrap();
            let answer = timeout(SOON, rx.recv()).await.expect("answered all the same");
            assert_eq!(answer, Some(ServerMsg::ImageUnavailable { hash }));
        }
        assert!(!sent.is_finished());
    }

    #[tokio::test]
    async fn a_closed_connection_isnt_kept_for_the_requests_it_left_behind() {
        let s = server().await;
        let (mut stream, _queue, rx, served) = serve(Device::connect(&s.ctx, "ash", false).await);
        // Far more than the allowance: their turns would take most of a minute.
        let (at_once, per_sec) = Costly::User.allowance();
        let late = 100;
        assert!(late as f64 / per_sec > 30.0);
        for _ in 0..at_once as usize + late {
            write_frame(&mut stream, &ClientMsg::FetchUser { uid: "nobody".into() }).await.unwrap();
        }
        // The connection goes, and its writer with it. What it sent is still there to read.
        drop(rx);

        let ended = timeout(Duration::from_secs(5), served).await.expect("the session ends").unwrap();
        assert_eq!(ended.unwrap_err().to_string(), "connection closed");
    }

    #[tokio::test]
    async fn a_flood_of_requests_is_slowed_to_its_allowance() {
        let s = server().await;
        // Before the connection, whose allowance starts out full.
        let started = std::time::Instant::now();
        let (mut stream, _queue, mut rx, served) = serve(Device::connect(&s.ctx, "ash", false).await);
        let (at_once, per_sec) = Costly::User.allowance();
        // Enough past the allowance that their turns take seconds: unpaced, the lot takes a
        // moment.
        let (at_once, late) = (at_once as usize, 4);
        for _ in 0..at_once + late {
            write_frame(&mut stream, &ClientMsg::FetchUser { uid: "nobody".into() }).await.unwrap();
        }
        drop(stream);

        // Every one is answered, in the end: none is refused or lost.
        for n in 0..at_once + late {
            let answer = timeout(SOON, rx.recv()).await.unwrap_or_else(|_| panic!("answer {n} never came"));
            assert!(matches!(answer, Some(ServerMsg::UserUnknown { uid }) if uid == "nobody"));
        }
        timeout(SOON, served).await.expect("the session ends").unwrap().unwrap();
        // But the ones past the allowance each waited their turn.
        let took = started.elapsed().as_secs_f64();
        assert!(took >= late as f64 / per_sec - 0.001, "{} requests answered in {took}s", at_once + late);
    }
}
