//! One server connection: connect, authenticate, then pump messages both ways.
//!
//! The transport differs by build: QUIC natively ([`quic`]), WebTransport in the browser
//! ([`web`]). Both hand over a control stream, and everything from the server's first reply on
//! is shared and lives here.

#[cfg(not(web))]
mod quic;
#[cfg(web)]
pub(crate) mod web;

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::bail;
use fireside_proto::{
    Category, Channel, ClientMsg, FrameError, MIN_PROTOCOL_VERSION, PRESENCE_VERSION, PROTOCOL_VERSION, Role,
    ServerInfo, ServerMsg, SessionId, UserInfo, read_frame, voice, write_frame,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::images::Images;
use crate::rt::{self, MaybeSend};
use crate::{Event, ServerEvent, ServerId, Shared};

pub struct Params {
    pub server: ServerId,
    pub address: String,
    pub fingerprint: Option<String>,
    pub privilege_key: Option<String>,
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
        let sink = shared.sink.clone();
        let emit = |event| sink(Event::Server { server, event });
        emit(ServerEvent::Connecting);
        #[cfg(not(web))]
        let served = quic::serve(params, &shared, rx, uid, &at).await;
        #[cfg(web)]
        let served = web::serve(params, &shared, rx, uid, &at).await;
        let reason = match served {
            Ok(reason) => reason,
            Err(e) => format!("{e:#}"),
        };
        if !at.closed.load(Ordering::Relaxed) {
            emit(ServerEvent::Disconnected { reason });
        }
    });
    Handle { tx, task, stage, ended }
}

/// The `Hello` that signs in as `uid`, with `material` signed: TLS keying material natively, the
/// server's challenge in the browser. Fails if the identity was switched meanwhile.
fn hello(
    shared: &Shared,
    uid: fireside_identity::Uid,
    material: &[u8],
    privilege_key: Option<String>,
) -> anyhow::Result<ClientMsg> {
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
        privilege_key,
        profile,
    })
}

/// What the server said to the `Hello`.
enum Reply {
    Welcomed(Box<Welcome>),
    /// Rejected, or closed meanwhile: why, for display.
    Ended(String),
}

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
            (shared.sink)(Event::Server { server, event: ServerEvent::Rejected(reason) });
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

impl Welcome {
    /// Tells the UI, registers the connection for direct messages, and sends what the session
    /// starts with: voice state, idleness and image fetches. Returns the channel for replies the core makes
    /// itself (image fetches and uploads, DMs), separate from the UI's because the UI dropping its
    /// sender is what closes the connection.
    async fn start<W: AsyncWrite + Unpin>(
        self,
        send: &mut W,
        shared: &Arc<Shared>,
        server: ServerId,
        link: usize,
        uid: fireside_identity::Uid,
    ) -> anyhow::Result<(mpsc::UnboundedSender<ClientMsg>, mpsc::UnboundedReceiver<ClientMsg>)> {
        let Welcome { version, session, info, roles, channels, users, categories } = self;
        let (internal_tx, internal_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let hashes = server_images(&info).chain(users.iter().filter_map(|u| u.avatar));
        let mut fetches: Vec<ClientMsg> = hashes.filter_map(|h| shared.images.want(h, &internal_tx)).collect();
        // Soundboard clips up front, so a sound plays as soon as someone plays it.
        fetches.extend(shared.audio.fetch_sounds(&info.sounds));
        let welcomed = (info.clone(), users.clone());
        let event = ServerEvent::Connected { version, session, info, roles, channels, users, categories };
        (shared.sink)(Event::Server { server, event });

        let (self_mute, self_deaf) = shared.audio.self_voice();
        if self_mute || self_deaf {
            write_frame(send, &ClientMsg::SetVoiceState { self_mute, self_deaf }).await?;
        }
        // Every session starts out active.
        if version >= PRESENCE_VERSION && shared.idle.load(Ordering::Relaxed) {
            write_frame(send, &ClientMsg::SetIdle { idle: true }).await?;
        }
        for msg in fetches {
            write_frame(send, &msg).await?;
        }
        // Direct messages: send what's queued for people here, and stop when this connection ends.
        let identity = shared.identity.read().unwrap();
        anyhow::ensure!(identity.uid() == uid, "switched identities");
        shared.files.connected(server, link, version, &welcomed.0, internal_tx.clone());
        shared.dms.connected(server, link, &welcomed.0, &welcomed.1, internal_tx.clone(), &identity);
        Ok((internal_tx, internal_rx))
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
    internal: (mpsc::UnboundedSender<ClientMsg>, mpsc::UnboundedReceiver<ClientMsg>),
) -> anyhow::Result<End>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin + MaybeSend + 'static,
{
    let (internal_tx, mut internal_rx) = internal;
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
                        deliver(&shared, server, uid, msg, &internal_tx)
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
    pump(send, version, rx, &mut internal_rx, ended).await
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
    version: u32,
    rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    internal_rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    ended: impl Future<Output = Result<String, oneshot::error::RecvError>>,
) -> anyhow::Result<End> {
    tokio::pin!(ended);
    loop {
        tokio::select! {
            Some(msg) = internal_rx.recv() => write_frame(send, &msg).await?,
            msg = rx.recv() => match msg {
                Some(msg) if understood(&msg, version) => write_frame(send, &msg).await?,
                Some(_) => {}
                None => return Ok(End::Closed),
            },
            reason = &mut ended => {
                return Ok(End::Lost(reason.unwrap_or_else(|_| "the connection's reader stopped".to_owned())));
            }
        }
    }
}

/// Whether a server on protocol `version` knows `msg`. Statuses are sent to every server at once
/// (idleness by the core itself), so they're left out here for servers too old for them.
fn understood(msg: &ClientMsg, version: u32) -> bool {
    !matches!(msg, ClientMsg::SetPresence { .. } | ClientMsg::SetIdle { .. }) || version >= PRESENCE_VERSION
}

/// Hands one server message to whatever needs it, and to the UI if it should see it.
fn deliver(
    shared: &Shared,
    server: ServerId,
    uid: fireside_identity::Uid,
    msg: ServerMsg,
    internal_tx: &mpsc::UnboundedSender<ClientMsg>,
) {
    shared.audio.message(server, &msg);
    #[cfg(not(web))]
    shared.video.message(server, &msg);
    let msg = shared.files.observe(server, msg).and_then(|msg| handle_images(shared, msg, internal_tx));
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
fn handle_images(shared: &Shared, msg: ServerMsg, out: &mpsc::UnboundedSender<ClientMsg>) -> Option<ServerMsg> {
    want_pictures(&shared.images, &msg, out);
    match &msg {
        ServerMsg::NeedImage { hash } => {
            match shared.images.bytes(hash) {
                Some(bytes) => {
                    let _ = out.send(ClientMsg::UploadImage { bytes });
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
        // The members list shows offline people's pictures too.
        ServerMsg::Members(members) => members.iter().for_each(|m| want(m.avatar)),
        ServerMsg::MemberUpdated(member) => want(member.avatar),
        // Those of webhooks and apps.
        ServerMsg::Available(available) => available.avatars.iter().for_each(|(_, hash)| want(Some(*hash))),
        _ => {}
    }
}

/// The server icon and custom emoji.
fn server_images(info: &fireside_proto::ServerInfo) -> impl Iterator<Item = fireside_proto::ImageHash> + '_ {
    info.icon.into_iter().chain(info.emoji.iter().map(|e| e.image))
}

#[cfg(test)]
mod tests {
    use fireside_proto::Presence;

    use super::*;

    #[test]
    fn servers_too_old_for_statuses_dont_get_them() {
        let idle = ClientMsg::SetIdle { idle: true };
        let away = ClientMsg::SetPresence { presence: Presence::Away };
        let leave = ClientMsg::LeaveVoice;
        assert!(!understood(&idle, PRESENCE_VERSION - 1) && !understood(&away, PRESENCE_VERSION - 1));
        assert!(understood(&idle, PRESENCE_VERSION) && understood(&away, PRESENCE_VERSION));
        assert!(understood(&leave, PRESENCE_VERSION - 1));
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
