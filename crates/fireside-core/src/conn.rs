//! One server connection: connect, authenticate, then pump messages both ways.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, ClientMsg, DEFAULT_PORT, FrameError, PROTOCOL_VERSION, ServerMsg,
    SessionId, TLS_SERVER_NAME, read_frame, voice, write_frame,
};
use hickory_resolver::proto::rr::{RData, rdata::SRV};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{Event, ServerEvent, ServerId, Shared};

/// Someone counts as speaking until this long after their last voice packet.
const SPEAKING_HOLD: Duration = Duration::from_millis(300);

/// Per-address QUIC handshake budget.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

pub struct Params {
    pub server: ServerId,
    pub address: String,
    pub fingerprint: Option<String>,
    pub privilege_key: Option<String>,
}

pub struct Handle {
    tx: mpsc::UnboundedSender<ClientMsg>,
    task: JoinHandle<()>,
    /// Set by [`Handle::close`]. A connection the core closed itself (replaced, removed, or
    /// dropped for an identity switch) doesn't report its end: a late `Disconnected` would
    /// land after the replacement's `Connecting` and mark a live server offline.
    closed: Arc<AtomicBool>,
}

impl Handle {
    pub fn send(&self, msg: ClientMsg) {
        let _ = self.tx.send(msg);
    }

    /// Dropping the sender makes the task close the connection cleanly. The abort is a backstop
    /// for a task still stuck connecting.
    pub fn close(self) {
        self.closed.store(true, Ordering::Relaxed);
        drop(self.tx);
        let task = self.task;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            task.abort();
        });
    }
}

/// Resolves `host:port` directly. A bare domain name (an invite without a port) uses its
/// `_fireside._udp.<host>` SRV records if it has any, and `<host>:DEFAULT_PORT` otherwise.
async fn resolve(address: &str) -> anyhow::Result<Vec<SocketAddr>> {
    let direct = if address.contains(':') {
        address.to_owned()
    } else {
        if let Some(addrs) = resolve_srv(address.trim_end_matches('.')).await? {
            return Ok(addrs);
        }
        format!("{address}:{DEFAULT_PORT}")
    };
    let addrs: Vec<SocketAddr> =
        tokio::net::lookup_host(&direct).await.with_context(|| format!("couldn't resolve {direct}"))?.collect();
    if addrs.is_empty() {
        bail!("{direct} has no addresses");
    }
    Ok(addrs)
}

/// `None` when `host` has no Fireside SRV records (or the lookup failed), so the caller falls
/// back to the default port.
async fn resolve_srv(host: &str) -> anyhow::Result<Option<Vec<SocketAddr>>> {
    let resolver = match hickory_resolver::TokioResolver::builder_tokio().and_then(|b| b.build()) {
        Ok(resolver) => resolver,
        Err(e) => {
            tracing::debug!("can't read the system DNS config, skipping SRV: {e}");
            return Ok(None);
        }
    };
    let mut records: Vec<SRV> = match resolver.srv_lookup(format!("_fireside._udp.{host}.")).await {
        Ok(lookup) => lookup
            .answers()
            .iter()
            .filter_map(|r| match &r.data {
                RData::SRV(srv) => Some(srv.clone()),
                _ => None,
            })
            .collect(),
        Err(e) => {
            tracing::debug!("no SRV record for {host}: {e}");
            return Ok(None);
        }
    };
    if records.is_empty() {
        return Ok(None);
    }
    // RFC 2782: a lone "." target means the service is deliberately not offered here.
    if records.iter().all(|srv| srv.target.is_root()) {
        bail!("{host} doesn't offer a Fireside server");
    }
    // Lowest priority first, then heavier weights first. RFC 2782 asks for a weighted random
    // pick within a priority; a fixed order is predictable and fine at this scale.
    records.sort_by_key(|srv| (srv.priority, std::cmp::Reverse(srv.weight)));
    let mut addrs = Vec::new();
    for srv in records.iter().filter(|srv| !srv.target.is_root()) {
        // Keep the trailing dot: the target is absolute, so DNS search suffixes mustn't apply.
        let target = srv.target.to_ascii();
        match tokio::net::lookup_host((target.as_str(), srv.port)).await {
            Ok(found) => addrs.extend(found),
            Err(e) => tracing::debug!("SRV target {target} for {host} didn't resolve: {e}"),
        }
    }
    if addrs.is_empty() {
        bail!("none of {host}'s SRV targets resolved");
    }
    Ok(Some(addrs))
}

pub fn spawn(params: Params, shared: Arc<Shared>) -> Handle {
    let (tx, rx) = mpsc::unbounded_channel();
    let closed = Arc::new(AtomicBool::new(false));
    let quiet = closed.clone();
    // Who this connection signs in as. A switch swaps the identity before closing connections,
    // so one still connecting mustn't pick up the new identity.
    let uid = shared.identity.read().unwrap().uid();
    let task = tokio::spawn(async move {
        let server = params.server;
        let sink = shared.sink.clone();
        let emit = |event| sink(Event::Server { server, event });
        emit(ServerEvent::Connecting);
        let reason = match serve(params, &shared, rx, uid, &quiet).await {
            Ok(reason) => reason,
            Err(e) => format!("{e:#}"),
        };
        if !quiet.load(Ordering::Relaxed) {
            emit(ServerEvent::Disconnected { reason });
        }
    });
    Handle { tx, task, closed }
}

/// Runs until the connection ends. Returns why, for display.
async fn serve(
    params: Params,
    shared: &Arc<Shared>,
    mut rx: mpsc::UnboundedReceiver<ClientMsg>,
    uid: fireside_identity::Uid,
    closed: &AtomicBool,
) -> anyhow::Result<String> {
    let server = params.server;
    let sink = &shared.sink;
    let emit = |event| sink(Event::Server { server, event });

    let addrs = resolve(&params.address).await?;

    let pinned = params.fingerprint.is_some();
    let (config, seen) = crate::tls::client_config(params.fingerprint)?;
    // Try each address in turn: names like `localhost` often resolve to IPv6 first while the
    // server only listens on IPv4, and QUIC would otherwise wait out the whole idle timeout.
    let mut last_error = anyhow!("couldn't reach {}", params.address);
    let mut established = None;
    for addr in addrs {
        let bind: SocketAddr = if addr.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
        let connecting = quinn::Endpoint::client(bind)
            .map_err(anyhow::Error::from)
            .and_then(|endpoint| Ok((endpoint.connect_with(config.clone(), addr, TLS_SERVER_NAME)?, endpoint)));
        let (connecting, endpoint) = match connecting {
            Ok(pair) => pair,
            Err(e) => {
                last_error = e.context(format!("couldn't reach {addr}"));
                continue;
            }
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
            Ok(Ok(conn)) => {
                established = Some((endpoint, conn));
                break;
            }
            Ok(Err(e)) if e.to_string().contains(crate::tls::FINGERPRINT_MISMATCH) => {
                bail!(
                    "{} (it may have been reinstalled, or someone is intercepting the connection)",
                    crate::tls::FINGERPRINT_MISMATCH
                )
            }
            Ok(Err(e)) => last_error = anyhow!(e).context(format!("couldn't reach {addr}")),
            Err(_) => last_error = anyhow!("couldn't reach {addr}: timed out"),
        }
    }
    let Some((endpoint, conn)) = established else { return Err(last_error) };
    if !pinned && let Some(fp) = seen.lock().unwrap().clone() {
        emit(ServerEvent::FingerprintLearned(fp));
    }

    // Handshake: one round trip, identity bound to this TLS session.
    let (mut send, mut recv) = conn.open_bi().await?;
    let mut keying = [0u8; AUTH_EXPORTER_LEN];
    conn.export_keying_material(&mut keying, AUTH_EXPORTER_LABEL, b"")
        .map_err(|_| anyhow!("TLS keying material export failed"))?;
    let (avatar, profile) = {
        let p = shared.profile.lock().unwrap();
        (p.avatar_hash(), p.card.clone())
    };
    let hello = {
        let id = shared.identity.read().unwrap();
        anyhow::ensure!(id.uid() == uid, "switched identities");
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            public_key: id.public_key(),
            counter: id.counter(),
            nickname: id.nickname.clone(),
            avatar,
            signature: id.sign_session(&keying).to_vec(),
            privilege_key: params.privilege_key,
            profile,
        }
    };
    write_frame(&mut send, &hello).await?;
    let mut fetches = Vec::new();
    let my_session;
    let welcomed;
    match read_frame::<_, ServerMsg>(&mut recv).await? {
        ServerMsg::Welcome { session, server: info, roles, channels, users, categories } => {
            if closed.load(Ordering::Relaxed) {
                return Ok("closed".to_owned());
            }
            my_session = session;
            welcomed = (info.clone(), users.clone());
            let hashes = server_images(&info).chain(users.iter().filter_map(|u| u.avatar));
            fetches.extend(hashes.filter_map(|h| shared.images.want(h)));
            shared.audio.connected(server, conn.clone(), session, &channels, &users, shared.self_voice());
            emit(ServerEvent::Connected { session, info, roles, channels, users, categories });
        }
        ServerMsg::Rejected(reason) => {
            let text = reason.to_string();
            emit(ServerEvent::Rejected(reason));
            return Ok(format!("rejected: {text}"));
        }
        other => bail!("unexpected first reply from server: {other:?}"),
    }

    // Unregisters from voice routing however this function exits, aborts included.
    let _voice = VoiceGuard { shared: shared.clone(), server, conn: conn.stable_id() };

    let (self_mute, self_deaf) = *shared.voice.read().unwrap();
    if self_mute || self_deaf {
        write_frame(&mut send, &ClientMsg::SetVoiceState { self_mute, self_deaf }).await?;
    }
    for msg in fetches {
        write_frame(&mut send, &msg).await?;
    }

    // Replies the reader generates itself (image fetches and uploads). A separate channel from
    // `rx`, because the UI dropping its sender is what closes the connection.
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<ClientMsg>();
    // Screen sharing: registered for this connection's life, frames on their own task.
    let _video = shared.video.connected(server, conn.clone(), my_session, internal_tx.clone());
    let video_rx = tokio::spawn(crate::video::receive(conn.clone(), shared.video.clone(), server));
    // Direct messages: send what's queued for people here, and stop when this connection ends.
    {
        let identity = shared.identity.read().unwrap();
        anyhow::ensure!(identity.uid() == uid, "switched identities");
        shared.dms.connected(server, conn.stable_id(), &welcomed.0, &welcomed.1, internal_tx.clone(), &identity);
    }
    let _dms = crate::dm::LinkGuard { shared: shared.clone(), server, conn: conn.stable_id() };
    // Control messages from the server, on their own task so reads are never cancelled midway.
    let mut reader = tokio::spawn({
        let shared = shared.clone();
        async move {
            loop {
                match read_frame::<_, ServerMsg>(&mut recv).await {
                    Ok(msg) => {
                        shared.audio.message(server, &msg, shared.self_voice());
                        shared.video.message(server, &msg);
                        let msg = handle_images(&shared, msg, &internal_tx).and_then(|msg| {
                            let identity = shared.identity.read().unwrap();
                            // Closing after a switch: this connection's DMs are the old identity's.
                            (identity.uid() == uid).then(|| shared.dms.observe(server, msg, &identity)).flatten()
                        });
                        if let Some(msg) = msg {
                            (shared.sink)(Event::Server { server, event: ServerEvent::Message(msg) });
                        }
                    }
                    Err(FrameError::Closed) => return "the server closed the connection".to_owned(),
                    Err(e) => return format!("connection lost: {e}"),
                }
            }
        }
    });
    // Voice packets: played by the audio engine, and they drive the speaking indicators.
    let voice_rx = tokio::spawn(receive_voice(conn.clone(), shared.clone(), server));

    let reason = loop {
        tokio::select! {
            Some(msg) = internal_rx.recv() => write_frame(&mut send, &msg).await?,
            msg = rx.recv() => match msg {
                Some(msg) => write_frame(&mut send, &msg).await?,
                None => {
                    conn.close(0u32.into(), b"bye");
                    break "disconnected".to_owned();
                }
            },
            reason = &mut reader => break reason.unwrap_or_else(|e| format!("reader failed: {e}")),
        }
    };
    voice_rx.abort();
    video_rx.abort();
    reader.abort();
    endpoint.wait_idle().await;
    Ok(reason)
}

/// Deals with image traffic so the UI never sees raw bytes. Returns the message if the UI should
/// get it.
fn handle_images(shared: &Shared, msg: ServerMsg, out: &mpsc::UnboundedSender<ClientMsg>) -> Option<ServerMsg> {
    let want = |hash: Option<fireside_proto::ImageHash>| {
        if let Some(fetch) = hash.and_then(|h| shared.images.want(h)) {
            let _ = out.send(fetch);
        }
    };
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
            shared.images.received(*hash, bytes);
            return None;
        }
        ServerMsg::ImageUnavailable { hash } => {
            shared.images.unavailable(*hash);
            return None;
        }
        ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) => want(user.avatar),
        ServerMsg::KnownUser(user) => want(user.avatar),
        ServerMsg::ServerUpdated(info) => server_images(info).for_each(|h| want(Some(h))),
        // The members list shows offline people's pictures too.
        ServerMsg::Members(members) => members.iter().for_each(|m| want(m.avatar)),
        ServerMsg::MemberUpdated(member) => want(member.avatar),
        _ => {}
    }
    Some(msg)
}

/// The server icon and custom emoji.
fn server_images(info: &fireside_proto::ServerInfo) -> impl Iterator<Item = fireside_proto::ImageHash> + '_ {
    info.icon.into_iter().chain(info.emoji.iter().map(|e| e.image))
}

/// Removes a connection from voice routing when dropped.
struct VoiceGuard {
    shared: Arc<Shared>,
    server: ServerId,
    conn: usize,
}

impl Drop for VoiceGuard {
    fn drop(&mut self) {
        self.shared.audio.disconnected(self.server, self.conn, self.shared.self_voice());
    }
}

/// Reads relayed voice, hands it to the audio engine and reports who's talking.
async fn receive_voice(conn: quinn::Connection, shared: Arc<Shared>, server: ServerId) {
    let mut last_heard: HashMap<SessionId, Instant> = HashMap::new();
    let sink = &shared.sink;
    let emit = |session, speaking| sink(Event::Server { server, event: ServerEvent::Speaking { session, speaking } });
    let mut sweep = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            packet = conn.read_datagram() => {
                let Ok(packet) = packet else { break };
                let Some((session, seq, opus)) = voice::decode_relayed(&packet) else { continue };
                shared.audio.received(server, session, seq, opus);
                if opus.is_empty() {
                    // End of a talk burst.
                    if last_heard.remove(&session).is_some() {
                        emit(session, false);
                    }
                } else if last_heard.insert(session, Instant::now()).is_none() {
                    emit(session, true);
                }
            }
            _ = sweep.tick() => {
                let now = Instant::now();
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
