//! One server connection: connect, authenticate, then pump messages both ways.
//!
//! The transport differs by build: QUIC natively ([`quic`]), WebTransport in the browser
//! ([`web`]). Both hand over a control stream, and everything from the server's first reply on
//! is shared and lives here.

#[cfg(not(web))]
mod bulk;
#[cfg(not(web))]
mod quic;
#[cfg(web)]
pub(crate) mod web;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::bail;
use fireside_proto::{
    AdminAction, Category, Channel, ClientMsg, FrameError, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, Role, ServerInfo,
    ServerMsg, SessionId, UserInfo, read_frame, stream_sound, voice, write_frame,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::dm::LinkGuard;
use crate::images::Images;
use crate::rt::{self, MaybeSend};
use crate::{Event, ServerEvent, ServerId, Shared};

pub struct Params {
    pub server: ServerId,
    pub address: String,
    pub fingerprint: Option<String>,
    pub privilege_key: Option<String>,
    /// What the browser came back with from signing in (see [`crate::sign_in`]).
    pub sign_in: Option<fireside_proto::sign_in::Code>,
}

pub struct Handle {
    tx: mpsc::UnboundedSender<ClientMsg>,
    task: rt::Task,
    stage: Arc<Stage>,
    /// Resolves once the task has ended.
    #[cfg_attr(web, allow(dead_code))]
    ended: oneshot::Receiver<()>,
}

/// How far along a connection is.
#[derive(Default)]
struct Stage {
    /// The server has let it in.
    welcomed: AtomicBool,
    /// Set by [`Handle::close`]. A connection the core closed itself (replaced, removed, or
    /// dropped for an identity switch) doesn't report its end: a late `Disconnected` would
    /// land after the replacement's `Connecting` and mark a live server offline.
    closed: AtomicBool,
}

impl Stage {
    /// Registers a connection for streams or direct messages, unless it was closed while it signed in:
    /// it may finish after the one that replaced it, and would take that one's place, then leave
    /// nobody there.
    fn if_wanted<T>(&self, register: impl FnOnce() -> T) -> Option<T> {
        (!self.closed.load(Ordering::Relaxed)).then(register)
    }
}

impl Handle {
    pub fn send(&self, msg: ClientMsg) {
        let _ = self.tx.send(msg);
    }

    /// Dropping the sender makes the task close the connection cleanly, once the server has read
    /// what was sent before. The abort is a backstop for a task still stuck connecting.
    pub fn close(self) {
        self.stage.closed.store(true, Ordering::Relaxed);
        drop(self.tx);
        let task = self.task;
        rt::spawn(async move {
            rt::sleep(std::time::Duration::from_secs(2)).await;
            task.abort();
        });
    }

    /// [`Handle::close`] when nothing runs after it: returns once the server has read what was sent
    /// before, or [`LAST_WORDS`] have passed. At once if it isn't connected.
    #[cfg(not(web))]
    pub async fn finish(self) {
        self.stage.closed.store(true, Ordering::Relaxed);
        drop(self.tx);
        if self.stage.welcomed.load(Ordering::Relaxed) {
            let _ = rt::timeout(LAST_WORDS + LAST_WORDS / 5, self.ended).await;
        }
        self.task.abort();
    }
}

pub fn spawn(params: Params, shared: Arc<Shared>) -> Handle {
    let (tx, rx) = mpsc::unbounded_channel();
    let stage = Arc::new(Stage::default());
    let at = stage.clone();
    let (running, ended) = oneshot::channel();
    // Who this connection signs in as. A switch swaps the identity before closing connections,
    // so one still connecting mustn't pick up the new identity.
    let uid = shared.identity.read().unwrap().uid();
    let task = rt::spawn(async move {
        let _running: oneshot::Sender<()> = running;
        let server = params.server;
        // Closed, or the identity switched, before it got to run.
        if !report(&shared, uid, &at, server, ServerEvent::Connecting) {
            return;
        }
        #[cfg(not(web))]
        let served = quic::serve(params, &shared, rx, uid, &at).await;
        #[cfg(web)]
        let served = web::serve(params, &shared, rx, uid, &at).await;
        let reason = match served {
            Ok(reason) => reason,
            Err(e) => format!("{e:#}"),
        };
        report(&shared, uid, &at, server, ServerEvent::Disconnected { reason });
    });
    Handle { tx, task, stage, ended }
}

/// Tells the UI how a connection that signs in as `uid` is doing, and returns true, unless the
/// core has closed it or the identity was switched. The identity stays locked meanwhile, so the
/// UI hears of a switch after anything reported here.
fn report(shared: &Shared, uid: fireside_identity::Uid, stage: &Stage, server: ServerId, event: ServerEvent) -> bool {
    report_after(shared, uid, stage, server, event, |_| {})
}

/// [`report`], doing `first` just before the UI hears, if it does.
fn report_after(
    shared: &Shared,
    uid: fireside_identity::Uid,
    stage: &Stage,
    server: ServerId,
    event: ServerEvent,
    first: impl FnOnce(&fireside_identity::Identity),
) -> bool {
    let identity = shared.identity.read().unwrap();
    let current = identity.uid() == uid && !stage.closed.load(Ordering::Relaxed);
    if current {
        first(&identity);
        (shared.sink)(Event::Server { server, event });
    }
    current
}

/// The `Hello` that signs in as `uid`, with `material` signed: TLS keying material natively, the
/// server's challenge in the browser. Fails if the identity was switched meanwhile.
fn hello(shared: &Shared, uid: fireside_identity::Uid, material: &[u8], params: &Params) -> anyhow::Result<ClientMsg> {
    let (avatar, profile) = {
        let p = shared.profile.lock().unwrap();
        (p.avatar_hash(), p.card.clone())
    };
    let id = shared.identity.read().unwrap();
    anyhow::ensure!(id.uid() == uid, "switched identities");
    Ok(ClientMsg::Hello {
        version: PROTOCOL_VERSION,
        public_key: id.public_key(),
        counter: id.counter(),
        nickname: id.nickname.clone(),
        avatar,
        signature: id.sign_session(material).to_vec(),
        privilege_key: params.privilege_key.clone(),
        profile,
        sign_in: params.sign_in.clone(),
    })
}

/// What the server said to the `Hello`.
enum Reply {
    Welcomed(Box<Welcome>),
    /// Rejected, or closed meanwhile: why, for display.
    Ended(String),
}

/// Where messages the core sends on a connection itself go, and those for the control stream.
type Internal = (Out, mpsc::UnboundedReceiver<ClientMsg>);

/// A successful sign-in.
struct Welcome {
    /// The server's protocol version.
    version: u32,
    session: SessionId,
    info: ServerInfo,
    roles: Vec<Role>,
    channels: Vec<Channel>,
    users: Vec<UserInfo>,
    categories: Vec<Category>,
}

/// Reads the server's answer to the `Hello`.
async fn read_reply<R: AsyncRead + Unpin>(
    recv: &mut R,
    shared: &Shared,
    server: ServerId,
    uid: fireside_identity::Uid,
    stage: &Stage,
) -> anyhow::Result<Reply> {
    match read_frame::<_, ServerMsg>(recv).await? {
        ServerMsg::Welcome { version, .. } if version < MIN_PROTOCOL_VERSION => {
            bail!("{}", too_old_server(Some(version)))
        }
        ServerMsg::Welcome { version, session, server: info, mut roles, channels, users, categories } => {
            if stage.closed.load(Ordering::Relaxed) {
                return Ok(Reply::Ended("closed".to_owned()));
            }
            stage.welcomed.store(true, Ordering::Relaxed);
            fireside_proto::perms::upgrade_roles(version, &mut roles);
            Ok(Reply::Welcomed(Box::new(Welcome { version, session, info, roles, channels, users, categories })))
        }
        ServerMsg::Rejected(reason) => {
            let text = reason.to_string();
            report(shared, uid, stage, server, ServerEvent::Rejected(reason));
            Ok(Reply::Ended(format!("rejected: {text}")))
        }
        other => bail!("unexpected first reply from server: {other:?}"),
    }
}

/// Why this client won't talk to a server older than [`MIN_PROTOCOL_VERSION`].
fn too_old_server(version: Option<u32>) -> String {
    let version = version.map_or_else(|| "v15 or older".to_owned(), |v| format!("v{v}"));
    format!(
        "this server runs an older Fireside (protocol {version}; this client needs \
         v{MIN_PROTOCOL_VERSION} or newer). Its admin needs to update it."
    )
}

/// Where the messages the core sends by itself go.
#[derive(Clone)]
struct Out {
    /// The control stream. Separate from the UI's channel because the UI dropping its sender is
    /// what closes the connection.
    control: mpsc::UnboundedSender<ClientMsg>,
    /// Pictures, sound clips and files: the bulk stream, if the server has those.
    bulk: Option<mpsc::UnboundedSender<ClientMsg>>,
}

impl Welcome {
    /// Tells the UI, registers the connection for files, voice (over `link`) and direct messages, and
    /// sends what the session starts with: voice state, idleness and image fetches. `uploads` leads to
    /// the bulk stream, if the server has those. Returns what takes it off those again, where the
    /// core's own messages go (image fetches and uploads, DMs), and those for the control stream.
    #[allow(clippy::too_many_arguments)]
    async fn start<W: AsyncWrite + Unpin>(
        self,
        send: &mut W,
        shared: &Arc<Shared>,
        server: ServerId,
        link: crate::voice::Link,
        uid: fireside_identity::Uid,
        stage: &Stage,
        uploads: Option<mpsc::UnboundedSender<ClientMsg>>,
    ) -> anyhow::Result<((VoiceGuard, LinkGuard), Internal)> {
        let Welcome { version, session, info, roles, channels, users, categories } = self;
        let (internal_tx, internal_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let pictures: Vec<_> =
            server_images(&info).chain(role_images(&roles)).chain(users.iter().filter_map(|u| u.avatar)).collect();
        // Soundboard clips up front, so a sound plays as soon as someone plays it.
        let fetches = shared.audio.fetch_sounds(&info.sounds);
        let welcomed = (info.clone(), users.clone(), roles.clone(), channels.clone());
        let event = ServerEvent::Connected { version, session, info, roles, channels, users, categories };
        let conn = crate::voice::link_id(&link);
        let (info, users, roles, channels) = &welcomed;
        // Ready for files and direct messages by the time the UI hears, as it may ask for some at once.
        // The latter sends what's queued for people here.
        let ready = |identity: &fireside_identity::Identity| {
            shared.files.connected(server, conn, version, info, internal_tx.clone(), uploads.clone());
            shared.dms.connected(server, conn, info, users, internal_tx.clone(), identity);
        };
        anyhow::ensure!(report_after(shared, uid, stage, server, event, ready), "closed while signing in");
        want_all(shared, pictures, &internal_tx);
        // Unregisters from files and direct messages, also if the rest of this fails.
        let links = LinkGuard { shared: shared.clone(), server, conn };
        // Not before: one that's no longer wanted would take voice from the one that replaced it.
        // Nothing needs it sooner, as no message is read from the server until this returns.
        shared.audio.connected(server, link, session, roles, channels, users, &info.sounds);
        // Unregisters from voice routing however the connection ends, aborts included.
        let voice = VoiceGuard { shared: shared.clone(), server, conn };

        let (self_mute, self_deaf) = shared.audio.self_voice();
        if self_mute || self_deaf {
            write_frame(send, &ClientMsg::SetVoiceState { self_mute, self_deaf }).await?;
        }
        // Every session starts out active.
        if shared.idle.load(Ordering::Relaxed) {
            write_frame(send, &ClientMsg::SetIdle { idle: true }).await?;
        }
        for msg in fetches {
            // A browser looks in what it saved first, on the way out (see `web::saved_first`).
            #[cfg(web)]
            let _ = internal_tx.send(msg);
            #[cfg(not(web))]
            write_frame(send, &msg).await?;
        }
        Ok(((voice, links), (Out { control: internal_tx, bulk: uploads }, internal_rx)))
    }
}

/// How a session ended.
enum End {
    /// The UI closed it.
    Closed,
    /// The server or the network ended it: why, for display.
    Lost(String),
}

/// Pumps a signed-in session until it ends: server messages to the UI (on their own task, so a
/// read is never cancelled midway), and the UI's and the core's messages to the server.
#[allow(clippy::too_many_arguments)]
async fn run<W, R>(
    send: &mut W,
    mut recv: R,
    shared: &Arc<Shared>,
    server: ServerId,
    version: u32,
    uid: fireside_identity::Uid,
    rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    internal: Internal,
) -> anyhow::Result<End>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin + MaybeSend + 'static,
{
    let (out, mut internal_rx) = internal;
    let bulk = out.bulk.clone();
    let (ended_tx, ended) = oneshot::channel::<String>();
    // Aborted however this function exits, so a cancelled connection stops delivering events.
    let _reader = AbortOnDrop(rt::spawn({
        let shared = shared.clone();
        async move {
            let reason = loop {
                match read_frame::<_, ServerMsg>(&mut recv).await {
                    Ok(mut msg) => {
                        if let ServerMsg::RolesUpdated(roles) = &mut msg {
                            fireside_proto::perms::upgrade_roles(version, roles);
                        }
                        deliver(&shared, server, uid, msg, &out)
                    }
                    // Most likely something from a newer server: leave it be.
                    Err(FrameError::Unknown(why)) => tracing::debug!("skipped an unknown message: {why}"),
                    Err(FrameError::Closed) => break "the server closed the connection".to_owned(),
                    Err(e) => break format!("connection lost: {e}"),
                }
            };
            let _ = ended_tx.send(reason);
        }
    }));
    pump(send, bulk, rx, &mut internal_rx, ended).await
}

/// How long a closing connection waits for the server to have read everything it was sent. Less
/// than the backstop in [`Handle::close`].
const LAST_WORDS: Duration = Duration::from_secs(1);

/// Someone counts as speaking until this long after their last voice packet.
const SPEAKING_HOLD: Duration = Duration::from_millis(300);

/// Removes a connection from voice routing when dropped.
struct VoiceGuard {
    shared: Arc<Shared>,
    server: ServerId,
    conn: usize,
}

impl Drop for VoiceGuard {
    fn drop(&mut self) {
        self.shared.audio.disconnected(self.server, self.conn);
    }
}

/// Reads relayed voice datagrams with `next` until it gives `None`, hands them to the audio
/// engine and reports who's talking.
async fn receive_voice<P, F>(mut next: impl FnMut() -> F, shared: Arc<Shared>, server: ServerId)
where
    P: AsRef<[u8]>,
    F: Future<Output = Option<P>>,
{
    let mut last_heard: HashMap<SessionId, rt::Instant> = HashMap::new();
    let sink = &shared.sink;
    let emit = |session, speaking| sink(Event::Server { server, event: ServerEvent::Speaking { session, speaking } });
    let mut sweep = rt::Interval::new(Duration::from_millis(100));
    // Kept across the sweeps: a browser's pending read can't be dropped without losing its packet.
    let mut packet = Box::pin(next());
    loop {
        tokio::select! {
            received = &mut packet => {
                let Some(received) = received else { break };
                packet = Box::pin(next());
                let Some((session, seq, opus)) = voice::decode_relayed(received.as_ref()) else { continue };
                if stream_sound::is_sound(opus) {
                    // A screen share's: never voice, so nobody is speaking.
                    if let Some(packet) = stream_sound::SoundPacket::from_payload(seq, opus) {
                        shared.video.sound(server, session, packet);
                    }
                    continue;
                }
                shared.audio.received(server, session, seq, opus);
                if opus.is_empty() {
                    // End of a talk burst.
                    if last_heard.remove(&session).is_some() {
                        emit(session, false);
                    }
                } else if last_heard.insert(session, rt::Instant::now()).is_none() {
                    emit(session, true);
                }
            }
            () = sweep.tick() => {
                let now = rt::Instant::now();
                last_heard.retain(|&session, heard| {
                    let fresh = now.duration_since(*heard) < SPEAKING_HOLD;
                    if !fresh {
                        emit(session, false);
                    }
                    fresh
                });
            }
        }
    }
}

struct AbortOnDrop(rt::Task);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn pump<W: AsyncWrite + Unpin>(
    send: &mut W,
    bulk: Option<mpsc::UnboundedSender<ClientMsg>>,
    rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    internal_rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    ended: impl Future<Output = Result<String, oneshot::error::RecvError>>,
) -> anyhow::Result<End> {
    tokio::pin!(ended);
    loop {
        tokio::select! {
            Some(msg) = internal_rx.recv() => write_frame(send, &msg).await?,
            msg = rx.recv() => match msg {
                Some(msg) => match (&msg, &bulk) {
                    (ClientMsg::Admin(AdminAction::AddSound { .. }), Some(bulk)) => {
                        let _ = bulk.send(msg);
                    }
                    // A stream's start or stop goes first if it came first: the server takes a start
                    // for the channel you're in by then. Only what's there now: an upload adds more
                    // as it's written.
                    (ClientMsg::JoinVoice { .. } | ClientMsg::LeaveVoice, _) => {
                        for _ in 0..internal_rx.len() {
                            let Ok(earlier) = internal_rx.try_recv() else { break };
                            write_frame(send, &earlier).await?;
                        }
                        write_frame(send, &msg).await?;
                    }
                    _ => write_frame(send, &msg).await?,
                },
                None => return Ok(End::Closed),
            },
            reason = &mut ended => {
                return Ok(End::Lost(reason.unwrap_or_else(|_| "the connection's reader stopped".to_owned())));
            }
        }
    }
}

/// Hands one server message to whatever needs it, and to the UI if it should see it.
fn deliver(shared: &Shared, server: ServerId, uid: fireside_identity::Uid, msg: ServerMsg, out: &Out) {
    shared.audio.message(server, &msg);
    shared.video.message(server, &msg);
    let msg = shared.files.observe(server, msg).and_then(|msg| handle_images(shared, msg, out));
    let msg = msg.and_then(|msg| {
        let identity = shared.identity.read().unwrap();
        // Closing after a switch: this connection's DMs are the old identity's.
        (identity.uid() == uid).then(|| shared.dms.observe(server, msg, &identity)).flatten()
    });
    if let Some(msg) = msg {
        (shared.sink)(Event::Server { server, event: ServerEvent::Message(msg) });
    }
}

/// Deals with image and sound traffic so the UI never sees raw bytes. Returns the message if the UI should
/// get it.
fn handle_images(shared: &Shared, msg: ServerMsg, to: &Out) -> Option<ServerMsg> {
    let out = &to.control;
    want_pictures(&shared.images, &msg, out);
    match &msg {
        ServerMsg::NeedImage { hash } => {
            match shared.images.bytes(hash) {
                Some(bytes) => {
                    let _ = to.bulk.as_ref().unwrap_or(out).send(ClientMsg::UploadImage { bytes });
                }
                None => tracing::warn!("server asked for an image this client doesn't have"),
            }
            return None;
        }
        ServerMsg::Image { hash, bytes } => {
            shared.images.received(*hash, bytes, out);
            return None;
        }
        ServerMsg::ImageUnavailable { hash } => {
            shared.images.unavailable(*hash, out);
            return None;
        }
        ServerMsg::SoundClip { hash, bytes } => {
            shared.audio.sound_received(*hash, bytes.as_deref());
            return None;
        }
        ServerMsg::ServerUpdated(info) => {
            for fetch in shared.audio.fetch_sounds(&info.sounds) {
                let _ = out.send(fetch);
            }
        }
        _ => {}
    }
    Some(msg)
}

/// Fetches the pictures a message mentions, unless they're here already.
fn want_pictures(images: &Images, msg: &ServerMsg, out: &mpsc::UnboundedSender<ClientMsg>) {
    let want = |hash: Option<fireside_proto::ImageHash>| {
        if let Some(fetch) = hash.and_then(|h| images.want(h, out)) {
            let _ = out.send(fetch);
        }
    };
    match msg {
        ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) => want(user.avatar),
        ServerMsg::KnownUser(user) => want(user.avatar),
        ServerMsg::ServerUpdated(info) => server_images(info).for_each(|h| want(Some(h))),
        ServerMsg::RolesUpdated(roles) => role_images(roles).for_each(|h| want(Some(h))),
        // The members list shows offline people's pictures too.
        ServerMsg::Members(members) => members.iter().for_each(|m| want(m.avatar)),
        ServerMsg::MemberUpdated(member) => want(member.avatar),
        ServerMsg::Bans { bans, .. } => bans.iter().for_each(|b| want(b.avatar)),
        ServerMsg::BanAdded(ban) => want(ban.avatar),
        // Those of webhooks and apps.
        ServerMsg::Available(available) => available.avatars.iter().for_each(|(_, hash)| want(Some(*hash))),
        _ => {}
    }
}

/// Fetches these pictures, unless they're here already, without anything waiting for it: reading
/// the cached ones takes a while when there are thousands, or the disk is slow. Stops when the
/// connection behind `out` ends.
fn want_all(
    shared: &Arc<Shared>,
    mut pictures: Vec<fireside_proto::ImageHash>,
    out: &mpsc::UnboundedSender<ClientMsg>,
) {
    // Each once: the answer for the first may be here, and be a refusal, before the second's turn.
    let mut seen = HashSet::new();
    pictures.retain(|hash| seen.insert(*hash));
    let (shared, out) = (shared.clone(), out.clone());
    rt::spawn_blocking(move || {
        for hash in pictures {
            if out.is_closed() {
                break;
            }
            if let Some(fetch) = shared.images.want(hash, &out) {
                let _ = out.send(fetch);
            }
        }
    });
}

/// The server icon and custom emoji.
fn server_images(info: &fireside_proto::ServerInfo) -> impl Iterator<Item = fireside_proto::ImageHash> + '_ {
    info.icon.into_iter().chain(info.emoji.iter().map(|e| e.image))
}

/// Pictures uploaded as role icons. The rest are custom emoji.
fn role_images(roles: &[fireside_proto::Role]) -> impl Iterator<Item = fireside_proto::ImageHash> + '_ {
    roles.iter().filter_map(|r| r.icon?.image(&[]))
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, RwLock};

    use fireside_identity::Identity;
    use fireside_proto::{RejectReason, RoleIcon};

    use super::*;
    use crate::store::{ImageStore, Paths};

    /// The core's state for a new identity, and what it tells the UI about servers.
    pub(super) fn core(name: &str) -> (Arc<Shared>, std::sync::mpsc::Receiver<ServerEvent>) {
        let paths = Paths { dir: std::env::temp_dir().join(format!("fireside-test-{name}-{}", std::process::id())) };
        let identity = Identity::generate("alpha").unwrap();
        let (tx, events) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: crate::Sink = Arc::new(move |event| {
            if let Event::Server { event, .. } = event {
                let _ = tx.lock().unwrap().send(event);
            }
        });
        let voice = crate::voice::Voice::start(
            &Default::default(),
            (true, true),
            sink.clone(),
            ImageStore::sounds(paths.sounds()),
        );
        let shared = Shared {
            idle: Default::default(),
            images: crate::Images::new(ImageStore::new(paths.images()), sink.clone()),
            profile: Default::default(),
            dms: crate::dm::Dms::load(paths.dms(identity.uid()), sink.clone()),
            files: Default::default(),
            video: crate::video::Video::new(sink.clone(), voice.audio.stream_sounds(), voice.passed_on.clone()),
            audio: voice,
            identity: RwLock::new(identity),
            paths,
            sink,
        };
        (Arc::new(shared), events)
    }

    /// Signs in to a server that says `answer`. `meanwhile` happens once that has been read, or
    /// before if it's a refusal, which is reported as it's read.
    async fn sign_in(shared: &Arc<Shared>, answer: ServerMsg, meanwhile: impl FnOnce(&Shared, &Stage)) -> bool {
        let uid = shared.identity.read().unwrap().uid();
        let stage = Stage::default();
        let mut wire = Vec::new();
        write_frame(&mut wire, &answer).await.unwrap();
        if matches!(answer, ServerMsg::Rejected(_)) {
            meanwhile(shared, &stage);
            assert!(matches!(read_reply(&mut &wire[..], shared, 1, uid, &stage).await, Ok(Reply::Ended(_))));
            return false;
        }
        let Ok(Reply::Welcomed(welcome)) = read_reply(&mut &wire[..], shared, 1, uid, &stage).await else {
            panic!("not welcomed")
        };
        meanwhile(shared, &stage);
        let (link, _endpoints) = crate::voice::tests::link().await;
        welcome.start(&mut Vec::new(), shared, 1, link, uid, &stage, None).await.is_ok()
    }

    /// Lets you in, as session 1.
    pub(super) fn welcome(users: Vec<UserInfo>) -> ServerMsg {
        let server = ServerInfo {
            name: "Test".into(),
            motd: String::new(),
            min_security_level: 0,
            icon: None,
            emoji: Vec::new(),
            direct_messages: false,
            sounds: Vec::new(),
            attachments: None,
        };
        let (roles, channels, categories) = Default::default();
        ServerMsg::Welcome { version: PROTOCOL_VERSION, session: 1, server, roles, channels, users, categories }
    }

    /// People with pictures of `size` bytes or so, the first `cached` of which are in the cache.
    fn pictured(shared: &Shared, people: usize, cached: usize, size: usize) -> Vec<UserInfo> {
        let store = ImageStore::new(shared.paths.images());
        let person = |n: usize| {
            // A GIF of one pixel, then a comment to make it as long and different from the others.
            let mut gif = b"GIF89a\x01\0\x01\0\0\0\0".to_vec();
            for block in 0..=size / 255 {
                gif.extend(b"\x21\xfe\xff");
                gif.extend((0..255).map(|i| (n.wrapping_mul(31) >> (i % 24)) as u8 ^ (block * 7 + i) as u8));
                gif.push(0);
            }
            gif.extend(b",\0\0\0\0\x01\0\x01\0\0\x02\x01\0\0;");
            let hash = fireside_proto::image::validate(&gif).unwrap();
            if n < cached {
                store.put(&gif).unwrap();
            }
            UserInfo {
                session: n as SessionId + 10,
                uid: format!("person {n}"),
                nickname: format!("person {n}"),
                avatar: Some(hash),
                roles: Vec::new(),
                first_seen: 0,
                voice_channel: None,
                voice: Default::default(),
                security_level: 8,
                profile: Default::default(),
                public_key: [0; 32],
                presence: Default::default(),
                idle: false,
                entry_sound: None,
            }
        };
        (0..people).map(person).collect()
    }

    /// The core's state with pictures in `store`, and everything it tells the UI, with when.
    fn core_with(name: &str, store: fn(std::path::PathBuf) -> ImageStore) -> (Arc<Shared>, Told) {
        let (shared, _) = core(name);
        let mut shared = Arc::into_inner(shared).unwrap();
        let (tx, told) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        shared.sink = Arc::new(move |event| drop(tx.lock().unwrap().send((rt::Instant::now(), event))));
        shared.images = crate::Images::new(store(shared.paths.images()), shared.sink.clone());
        (Arc::new(shared), told)
    }

    type Told = std::sync::mpsc::Receiver<(rt::Instant, Event)>;

    /// Signs in to a server with these people on it. The connection ends when what this returns goes.
    async fn signed_in(shared: &Arc<Shared>, users: Vec<UserInfo>) -> ((VoiceGuard, LinkGuard), Internal) {
        signed_in_with(shared, users, Vec::new()).await
    }

    /// [`signed_in`], where there are roles too.
    async fn signed_in_with(
        shared: &Arc<Shared>,
        users: Vec<UserInfo>,
        roles: Vec<Role>,
    ) -> ((VoiceGuard, LinkGuard), Internal) {
        let uid = shared.identity.read().unwrap().uid();
        let ServerMsg::Welcome { version, session, server: info, channels, users, categories, .. } = welcome(users)
        else {
            unreachable!()
        };
        let welcome = Welcome { version, session, info, roles, channels, users, categories };
        let (link, _endpoints) = crate::voice::tests::link().await;
        welcome.start(&mut Vec::new(), shared, 1, link, uid, &Stage::default(), None).await.unwrap()
    }

    /// The pictures the UI was sent, in order, until none has come for a while.
    fn shown(told: &Told) -> Vec<fireside_proto::ImageHash> {
        std::iter::from_fn(|| told.recv_timeout(Duration::from_millis(500)).ok())
            .filter_map(|(_, event)| if let Event::ImageReady { hash, .. } = event { Some(hash) } else { None })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn signing_in_doesnt_wait_for_pictures() {
        let (shared, told) = core_with("slow-pictures", ImageStore::slow);
        let mut users = pictured(&shared, 70, 60, 100);
        // Some are shared, both cached ones and not.
        users.extend(users.clone().into_iter().step_by(7));
        let (guards, (out, mut sent)) = signed_in(&shared, users.clone()).await;
        let first = told.recv().unwrap().1;
        assert!(matches!(first, Event::Server { event: ServerEvent::Connected { .. }, .. }));
        // Each of the others is shown or fetched, once.
        let mut shown = shown(&told);
        let mut fetched: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|msg| if let ClientMsg::FetchImage { hash } = msg { hash } else { panic!("{msg:?}") })
            .collect();
        assert_eq!((shown.len(), fetched.len()), (60, 10));
        shown.append(&mut fetched);
        let all: HashSet<_> = shown.into_iter().collect();
        assert_eq!(all, users.iter().filter_map(|u| u.avatar).collect());
        drop((guards, out));
        let _ = std::fs::remove_dir_all(&shared.paths.dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pictures_stop_being_read_when_the_connection_ends() {
        let (shared, told) = core_with("pictures-stop", ImageStore::slow);
        let users = pictured(&shared, 60, 60, 100);
        let connection = signed_in(&shared, users.clone()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(connection);
        let mut before = shown(&told);
        assert!(before.len() < 40, "read on after it ended: {}", before.len());
        // The next one has the rest, and none twice.
        let connection = signed_in(&shared, users).await;
        before.extend(shown(&told));
        assert_eq!(before.len(), 60);
        assert_eq!(before.iter().collect::<HashSet<_>>().len(), 60);
        drop(connection);
        let _ = std::fs::remove_dir_all(&shared.paths.dir);
    }

    /// From the server's `Welcome` until the UI hears of it, and until it has everyone's picture.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "a timing"]
    async fn time_signing_in_with_cached_pictures() {
        type Store = fn(std::path::PathBuf) -> ImageStore;
        let disks: [(&str, Store, usize); 4] = [
            ("", ImageStore::new, 50),
            ("", ImageStore::new, 1_000),
            ("", ImageStore::new, 2_500),
            (" on a slow disk", ImageStore::slow, 200),
        ];
        for (disk, store, people) in disks {
            for run in 1..=3 {
                let (shared, told) = core_with("time-pictures", store);
                let users = pictured(&shared, people, people, 20_000);
                let start = rt::Instant::now();
                let connection = signed_in(&shared, users).await;
                let returned = start.elapsed();
                let (mut connected, mut pictures) = (Duration::ZERO, Duration::ZERO);
                let mut left = people + 1;
                while left > 0 {
                    let (at, event) = told.recv().unwrap();
                    match event {
                        Event::ImageReady { .. } => pictures = pictures.max(at - start),
                        Event::Server { event: ServerEvent::Connected { .. }, .. } => connected = at - start,
                        _ => continue,
                    }
                    left -= 1;
                }
                println!(
                    "{people} pictures{disk}, run {run}: signed in {connected:?}, reading messages {returned:?}, \
                     every picture {pictures:?}"
                );
                drop(connection);
                let _ = std::fs::remove_dir_all(&shared.paths.dir);
            }
        }
    }

    /// It's saved with what the server had of it, so that connecting as it doesn't clear that.
    #[tokio::test]
    async fn an_identity_brought_back_keeps_its_profile() {
        let (shared, _events) = core("restore");
        let old = Identity::generate("Misty").unwrap();
        let profile = fireside_proto::UserProfile { bio: "Water, mostly.".into(), ..Default::default() };
        shared.restore_identity(&old.to_file_string(), Some([7; 32]), &profile).unwrap();
        let uid = old.uid().to_string();
        assert!(shared.switch_identity(&uid).unwrap());
        let Ok(ClientMsg::Hello { nickname, avatar, profile: said, .. }) = hello(
            &shared,
            old.uid(),
            b"",
            &Params { server: 1, address: String::new(), fingerprint: None, privilege_key: None, sign_in: None },
        ) else {
            panic!("no hello")
        };
        assert_eq!((nickname.as_str(), avatar, said), ("Misty", Some([7; 32]), profile));
        // One that's here already stays as it is, in use or not.
        let bad = fireside_proto::UserProfile { bio: "Buy my coins".into(), ..Default::default() };
        shared.restore_identity(&old.to_file_string(), None, &bad).unwrap();
        assert_eq!(shared.profile.lock().unwrap().card.bio, "Water, mostly.");

        // Its sealed copy goes with it when it's deleted here.
        let code = fireside_identity::backup::RecoveryCode::generate().unwrap();
        let backup = fireside_identity::backup::Backup::seal(&old, &code, 1).unwrap();
        crate::store::save_backup(&shared.paths, &backup).unwrap();
        assert_eq!(crate::store::load_backup(&shared.paths, old.uid()).unwrap(), Some(backup));
        let first = crate::store::list_saved_identities(&shared.paths, old.uid())[0].identity.uid();
        shared.switch_identity(&first.to_string()).unwrap();
        crate::store::forget_identity(&shared.paths, old.uid()).unwrap();
        assert_eq!(crate::store::load_backup(&shared.paths, old.uid()).unwrap(), None);
        let _ = std::fs::remove_dir_all(&shared.paths.dir);
    }

    #[tokio::test]
    async fn a_sign_in_that_finishes_too_late_isnt_reported() {
        let (shared, events) = core("late-sign-in");
        let refusal = || ServerMsg::Rejected(RejectReason::Banned { reason: "spam".into() });
        let switch = |shared: &Shared, _: &Stage| {
            *shared.identity.write().unwrap() = Identity::generate("beta").unwrap();
        };
        let close = |_: &Shared, stage: &Stage| stage.closed.store(true, Ordering::Relaxed);

        assert!(sign_in(&shared, welcome(Vec::new()), |_, _| {}).await);
        assert!(matches!(events.try_recv(), Ok(ServerEvent::Connected { .. })));
        sign_in(&shared, refusal(), |_, _| {}).await;
        assert!(matches!(events.try_recv(), Ok(ServerEvent::Rejected(_))));
        for answer in [welcome(Vec::new()), refusal()] {
            assert!(!sign_in(&shared, answer.clone(), switch).await);
            assert!(!sign_in(&shared, answer, close).await);
            assert!(events.try_recv().is_err());
        }
    }

    /// The UI may fetch a file as soon as it hears.
    #[tokio::test]
    async fn files_are_ready_once_a_sign_in_is_reported_and_until_it_ends() {
        let (shared, _events) = core("files-ready");
        let mut shared = Arc::into_inner(shared).unwrap();
        let (tx, ready) = std::sync::mpsc::channel();
        let (tx, files) = (Mutex::new(tx), shared.files.clone());
        shared.sink = Arc::new(move |event| {
            if let Event::Server { event: ServerEvent::Connected { .. }, .. } = event {
                let _ = tx.lock().unwrap().send(files.holders(&[1]));
            }
        });
        let shared = Arc::new(shared);
        assert!(sign_in(&shared, welcome(Vec::new()), |_, _| {}).await);
        assert_eq!(ready.try_recv(), Ok(vec![1]));
        assert!(shared.files.holders(&[1]).is_empty(), "still there after it ended");
        // One that's no longer wanted never gets there.
        let close = |_: &Shared, stage: &Stage| stage.closed.store(true, Ordering::Relaxed);
        assert!(!sign_in(&shared, welcome(Vec::new()), close).await);
        assert!(ready.try_recv().is_err() && shared.files.holders(&[1]).is_empty());
    }

    /// It would take voice from the one that replaced it, and off again as it ends.
    #[tokio::test]
    async fn a_sign_in_that_finishes_too_late_leaves_voice_to_the_one_after_it() {
        let (shared, _events) = core("late-voice");
        let me = UserInfo {
            session: 1,
            uid: "me".into(),
            nickname: "me".into(),
            avatar: None,
            roles: Vec::new(),
            first_seen: 0,
            voice_channel: Some(1),
            voice: Default::default(),
            security_level: 8,
            profile: Default::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        };
        let (link, _endpoints) = crate::voice::tests::link().await;
        shared.audio.connected(1, link, 1, &[], &[], std::slice::from_ref(&me), &[]);
        let in_use = |shared: &Shared| shared.audio.stats().map(|s| s.remote);
        let before = in_use(&shared);
        assert!(before.is_some());
        let close = |_: &Shared, stage: &Stage| stage.closed.store(true, Ordering::Relaxed);
        let switch = |shared: &Shared, _: &Stage| {
            *shared.identity.write().unwrap() = Identity::generate("beta").unwrap();
        };
        assert!(!sign_in(&shared, welcome(vec![me.clone()]), close).await);
        assert_eq!(in_use(&shared), before);
        assert!(!sign_in(&shared, welcome(vec![me.clone()]), switch).await);
        assert_eq!(in_use(&shared), before);
        // One that's wanted takes over, and leaves nothing behind.
        assert!(sign_in(&shared, welcome(vec![me]), |_, _| {}).await);
        assert_eq!(in_use(&shared), None);
    }

    /// As with voice, but it can also be closed after it was reported, while `start` still writes.
    #[tokio::test]
    async fn one_closed_as_it_signs_in_leaves_streams_to_the_one_after_it() {
        let (shared, _events) = core("late-streams");
        let register = async |stage: &Stage| {
            let (link, _endpoints) = crate::voice::tests::link().await;
            let (control, _) = mpsc::unbounded_channel();
            stage.if_wanted(|| shared.video.connected(1, link, 1, control))
        };
        let (old, new) = (Stage::default(), Stage::default());
        old.closed.store(true, Ordering::Relaxed);
        let current = register(&new).await;
        assert!(current.is_some() && shared.video.is_connected(1));
        drop(register(&old).await);
        // Guards unregister on a thread of their own.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(shared.video.is_connected(1), "the one after it can still watch");
        drop(current);
        while shared.video.is_connected(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The one after it would get no direct messages, and send none.
    #[tokio::test]
    async fn one_closed_as_it_signs_in_leaves_direct_messages_to_the_one_after_it() {
        let (shared, _events) = core("late-messages");
        let uid = shared.identity.read().unwrap().uid();
        let answer = welcome(Vec::new());
        let mut wire = Vec::new();
        write_frame(&mut wire, &answer).await.unwrap();
        let ServerMsg::Welcome { server: info, .. } = answer else { unreachable!() };
        let stage = Stage::default();
        let Ok(Reply::Welcomed(welcomed)) = read_reply(&mut &wire[..], &shared, 1, uid, &stage).await else {
            panic!("not welcomed")
        };
        let (link, _endpoints) = crate::voice::tests::link().await;
        // Too little room for the voice state it starts with, so it waits for that to be read.
        let (mut send, mut far) = tokio::io::duplex(1);
        let mut starting = Box::pin(welcomed.start(&mut send, &shared, 1, link, uid, &stage, None));
        assert!(rt::timeout(Duration::from_millis(50), &mut starting).await.is_err(), "it's still writing");
        stage.closed.store(true, Ordering::Relaxed);
        let (control, mut queue) = mpsc::unbounded_channel();
        shared.dms.connected(1, usize::MAX, &info, &[], control, &shared.identity.read().unwrap());
        let (started, said) = tokio::join!(starting, read_frame::<_, ClientMsg>(&mut far));
        assert!(matches!(said, Ok(ClientMsg::SetVoiceState { .. })));
        drop(started);
        assert_eq!(queue.try_recv(), Err(mpsc::error::TryRecvError::Empty), "it was taken off");
    }

    /// What the UI sent since it heard of the connection still has to go out.
    #[tokio::test]
    async fn an_identity_switch_as_it_signs_in_loses_nothing() {
        let (shared, _events) = core("switch-signing-in");
        let uid = shared.identity.read().unwrap().uid();
        let mut wire = Vec::new();
        write_frame(&mut wire, &welcome(Vec::new())).await.unwrap();
        let stage = Stage::default();
        let Ok(Reply::Welcomed(welcomed)) = read_reply(&mut &wire[..], &shared, 1, uid, &stage).await else {
            panic!("not welcomed")
        };
        let (link, _endpoints) = crate::voice::tests::link().await;
        // Too little room for the voice state it starts with, so it waits for that to be read.
        let (mut send, mut far) = tokio::io::duplex(1);
        let mut starting = Box::pin(welcomed.start(&mut send, &shared, 1, link, uid, &stage, None));
        assert!(rt::timeout(Duration::from_millis(50), &mut starting).await.is_err(), "it's still writing");
        *shared.identity.write().unwrap() = Identity::generate("beta").unwrap();
        stage.closed.store(true, Ordering::Relaxed);
        let (started, _) = tokio::join!(starting, read_frame::<_, ClientMsg>(&mut far));
        assert!(started.is_ok(), "it stopped before sending what was queued");
    }

    /// The UI may open a conversation as soon as it hears.
    #[tokio::test]
    async fn conversations_open_as_soon_as_the_ui_hears() {
        use crate::dm::{DmCommand, DmEvent, Dms};
        let (shared, _) = core("ready-messages");
        let mut shared = Arc::into_inner(shared).unwrap();
        let me = shared.identity.get_mut().unwrap().clone();
        let friend = Identity::generate("friend").unwrap();
        let friend_uid = friend.uid().to_string();
        let (tx, told) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        shared.dms = Dms::load(
            shared.paths.dms(me.uid()),
            Arc::new(move |event| {
                if let Event::Dm(DmEvent::Opened(_) | DmEvent::Problem { .. }) = event {
                    let _ = tx.lock().unwrap().send(event);
                }
            }),
        );
        let core = Arc::new(std::sync::OnceLock::<std::sync::Weak<Shared>>::new());
        let (ui, uid) = (core.clone(), friend_uid.clone());
        shared.sink = Arc::new(move |event| {
            if let Event::Server { event: ServerEvent::Connected { .. }, .. } = event {
                let core = ui.get().unwrap().upgrade().unwrap();
                core.dms.command(DmCommand::Open { server: 1, uid: uid.clone() }, &me);
            }
        });
        let mut user = pictured(&shared, 1, 0, 1).remove(0);
        (user.uid, user.public_key) = (friend_uid.clone(), friend.public_key());
        let shared = Arc::new(shared);
        core.set(Arc::downgrade(&shared)).unwrap();
        assert!(sign_in(&shared, welcome(vec![user]), |_, _| {}).await);
        let told = told.try_recv();
        assert!(matches!(&told, Ok(Event::Dm(DmEvent::Opened(uid))) if *uid == friend_uid), "{told:?}");
    }

    /// A stream that starts just before you switch belongs to the channel you were in.
    #[tokio::test]
    async fn a_switch_of_voice_channel_follows_what_the_core_said_before_it() {
        // Several times, as either queue could have gone first by chance.
        for asked in [ClientMsg::JoinVoice { channel: 4 }, ClientMsg::LeaveVoice].into_iter().cycle().take(40) {
            let (ui, mut rx) = mpsc::unbounded_channel();
            let (control, mut internal_rx) = mpsc::unbounded_channel();
            let said = [1, 2].map(|stream| ClientMsg::StopVideo { stream });
            for msg in said.clone() {
                control.send(msg).unwrap();
            }
            ui.send(asked.clone()).unwrap();
            drop(ui);
            let mut wire = Vec::new();
            let end = pump(&mut wire, None, &mut rx, &mut internal_rx, std::future::pending()).await;
            assert!(matches!(end, Ok(End::Closed)));
            let mut wire = &wire[..];
            for want in said.into_iter().chain([asked]) {
                assert_eq!(read_frame::<_, ClientMsg>(&mut wire).await.unwrap(), want);
            }
        }
    }

    /// Each message written makes room for another, as uploads without a stream of their own do.
    struct Uploading {
        control: mpsc::UnboundedSender<ClientMsg>,
        left: usize,
        wire: Vec<u8>,
    }

    impl AsyncWrite for Uploading {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.left > 0 {
                self.left -= 1;
                self.control.send(ClientMsg::StopVideo { stream: 1 }).unwrap();
            }
            self.wire.extend_from_slice(bytes);
            std::task::Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn leaving_voice_doesnt_wait_for_an_upload_to_end() {
        let (ui, mut rx) = mpsc::unbounded_channel();
        let (control, mut internal_rx) = mpsc::unbounded_channel();
        control.send(ClientMsg::StopVideo { stream: 1 }).unwrap();
        ui.send(ClientMsg::LeaveVoice).unwrap();
        let mut send = Uploading { control, left: 1000, wire: Vec::new() };
        // Everything goes out well within this.
        let pumping = pump(&mut send, None, &mut rx, &mut internal_rx, std::future::pending());
        assert!(rt::timeout(Duration::from_millis(500), pumping).await.is_err());
        let mut wire = &send.wire[..];
        let mut before = 0;
        while read_frame::<_, ClientMsg>(&mut wire).await.unwrap() != ClientMsg::LeaveVoice {
            before += 1;
        }
        assert!(before < 200, "{before} messages went before it");
    }

    /// The server may keep the rest of the connection open, and then nothing else ends it.
    #[tokio::test]
    async fn losing_the_control_stream_ends_the_connection() {
        let (shared, events) = core("lost-control");
        let (_link, _far, [server, _client]) = crate::voice::tests::link_and_far_end().await;
        let params = Params {
            server: 1,
            address: server.local_addr().unwrap().to_string(),
            fingerprint: None,
            privilege_key: None,
            sign_in: None,
        };
        let connection = spawn(params, shared);
        let conn = server.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_frame(&mut recv).await, Ok(ClientMsg::Hello { .. })));
        write_frame(&mut send, &welcome(Vec::new())).await.unwrap();
        send.finish().unwrap();
        assert!(rt::timeout(Duration::from_secs(5), connection.ended).await.is_ok(), "it's still there");
        assert!(matches!(events.try_iter().last(), Some(ServerEvent::Disconnected { .. })));
    }

    /// `Connecting` after that would leave the server showing it for good.
    #[tokio::test]
    async fn a_connection_that_starts_too_late_says_nothing() {
        let (shared, events) = core("late-start");
        // Nobody answers there.
        let nobody = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let start = || {
            let params = Params {
                server: 1,
                address: nobody.local_addr().unwrap().to_string(),
                fingerprint: None,
                privilege_key: None,
                sign_in: None,
            };
            spawn(params, shared.clone())
        };
        // Neither runs before this waits for something.
        let switched = start();
        *shared.identity.write().unwrap() = Identity::generate("beta").unwrap();
        assert!(switched.ended.await.is_err(), "it's over");
        let closed = start();
        closed.stage.closed.store(true, Ordering::Relaxed);
        assert!(closed.ended.await.is_err());
        assert!(events.try_recv().is_err());
        let wanted = start();
        while events.try_recv().map(|e| assert!(matches!(e, ServerEvent::Connecting))).is_err() {
            tokio::task::yield_now().await;
        }
        wanted.close();
    }

    fn role_with(icon: RoleIcon) -> Role {
        Role {
            id: 7,
            name: "Trainers".into(),
            color: None,
            color_end: None,
            permissions: fireside_proto::Permissions::NONE,
            position: 1,
            hoist: false,
            mentionable: false,
            icon: Some(icon),
        }
    }

    #[tokio::test]
    async fn fetches_the_pictures_of_roles() {
        let (shared, _events) = core("role-pictures");
        let roles = |n: u8| vec![role_with(RoleIcon::Image([n; 32])), role_with(RoleIcon::Emoji(1))];
        let (_guards, (_out, mut sent)) = signed_in_with(&shared, Vec::new(), roles(1)).await;
        assert_eq!(sent.recv().await, Some(ClientMsg::FetchImage { hash: [1; 32] }), "there at sign-in");
        let (out, mut sent) = mpsc::unbounded_channel();
        want_pictures(&shared.images, &ServerMsg::RolesUpdated(roles(2)), &out);
        assert_eq!(sent.try_recv().ok(), Some(ClientMsg::FetchImage { hash: [2; 32] }), "set later");
        assert!(sent.try_recv().is_err(), "an emoji isn't fetched by its role");
        let _ = std::fs::remove_dir_all(&shared.paths.dir);
    }

    #[test]
    fn fetches_the_pictures_of_webhooks_and_apps() {
        let dir = std::env::temp_dir().join(format!("fireside-test-webhook-pictures-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, ready) = std::sync::mpsc::channel();
        let sink = Arc::new(move |event| drop(tx.send(event)));
        let images = Images::new(crate::store::ImageStore::new(dir.clone()), sink);
        // A GIF of one pixel.
        let picture = b"GIF89a\x01\0\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x01\0\0;".to_vec();
        let hash = fireside_proto::image::validate(&picture).unwrap();
        let avatars = vec![("webhook.1".to_owned(), hash)];
        let msg = ServerMsg::Available(fireside_proto::integration::Available { commands: Vec::new(), avatars });
        let (out, mut sent) = mpsc::unbounded_channel();
        want_pictures(&images, &msg, &out);
        assert_eq!(sent.try_recv().ok(), Some(ClientMsg::FetchImage { hash }));
        images.received(hash, &picture, &out);
        let shown = ready.try_recv();
        assert!(matches!(&shown, Ok(Event::ImageReady { hash: h, bytes }) if *h == hash && **bytes == picture[..]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
