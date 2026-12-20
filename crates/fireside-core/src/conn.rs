//! One server connection: connect, authenticate, then pump messages both ways.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, ClientMsg, FrameError, PROTOCOL_VERSION, ServerMsg, SessionId,
    TLS_SERVER_NAME, read_frame, voice, write_frame,
};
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
}

impl Handle {
    pub fn send(&self, msg: ClientMsg) {
        let _ = self.tx.send(msg);
    }

    /// Dropping the sender makes the task close the connection cleanly. The abort is a backstop
    /// for a task still stuck connecting.
    pub fn close(self) {
        drop(self.tx);
        let task = self.task;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            task.abort();
        });
    }
}

pub fn spawn(params: Params, shared: Arc<Shared>) -> Handle {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let server = params.server;
        let sink = shared.sink.clone();
        let emit = |event| sink(Event::Server { server, event });
        emit(ServerEvent::Connecting);
        let reason = match serve(params, &shared, rx).await {
            Ok(reason) => reason,
            Err(e) => format!("{e:#}"),
        };
        emit(ServerEvent::Disconnected { reason });
    });
    Handle { tx, task }
}

/// Runs until the connection ends. Returns why, for display.
async fn serve(
    params: Params,
    shared: &Arc<Shared>,
    mut rx: mpsc::UnboundedReceiver<ClientMsg>,
) -> anyhow::Result<String> {
    let server = params.server;
    let sink = &shared.sink;
    let emit = |event| sink(Event::Server { server, event });

    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&params.address)
        .await
        .with_context(|| format!("couldn't resolve {}", params.address))?
        .collect();
    if addrs.is_empty() {
        bail!("{} has no addresses", params.address);
    }

    let pinned = params.fingerprint.is_some();
    let (config, seen) = crate::tls::client_config(params.fingerprint)?;
    // Try each address in turn: names like `localhost` often resolve to IPv6 first while the
    // server only listens on IPv4, and QUIC would otherwise wait out the whole idle timeout.
    let mut last_error = anyhow!("couldn't reach {}", params.address);
    let mut established = None;
    for addr in addrs {
        let bind: SocketAddr = if addr.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
        let endpoint = quinn::Endpoint::client(bind)?;
        match tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect_with(config.clone(), addr, TLS_SERVER_NAME)?).await
        {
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
    let avatar = shared.profile.lock().unwrap().avatar_hash();
    let hello = {
        let id = shared.identity.read().unwrap();
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            public_key: id.public_key(),
            counter: id.counter(),
            nickname: id.nickname.clone(),
            avatar,
            signature: id.sign_session(&keying).to_vec(),
            privilege_key: params.privilege_key,
        }
    };
    write_frame(&mut send, &hello).await?;
    let mut fetches = Vec::new();
    match read_frame::<_, ServerMsg>(&mut recv).await? {
        ServerMsg::Welcome { session, server: info, groups, channels, users } => {
            let hashes = info.icon.into_iter().chain(users.iter().filter_map(|u| u.avatar));
            fetches.extend(hashes.filter_map(|h| shared.images.want(h)));
            shared.audio.connected(server, conn.clone(), session, &channels, &users, shared.self_voice());
            emit(ServerEvent::Connected { session, info, groups, channels, users });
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
    // Control messages from the server, on their own task so reads are never cancelled midway.
    let mut reader = tokio::spawn({
        let shared = shared.clone();
        async move {
            loop {
                match read_frame::<_, ServerMsg>(&mut recv).await {
                    Ok(msg) => {
                        shared.audio.message(server, &msg, shared.self_voice());
                        if let Some(msg) = handle_images(&shared, msg, &internal_tx) {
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
        ServerMsg::ServerUpdated(info) => want(info.icon),
        _ => {}
    }
    Some(msg)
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
