//! One server connection: connect, authenticate, then pump messages both ways.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use anyhow::{Context, anyhow, bail};
use fireside_identity::Identity;
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, ClientMsg, FrameError, PROTOCOL_VERSION, ServerMsg, TLS_SERVER_NAME,
    read_frame, voice, write_frame,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{Event, ServerEvent, ServerId, Sink};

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

pub fn spawn(params: Params, identity: Arc<RwLock<Identity>>, sink: Sink) -> Handle {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let server = params.server;
        let emit = |event| sink(Event::Server { server, event });
        emit(ServerEvent::Connecting);
        let reason = match serve(params, identity, &sink, rx).await {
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
    identity: Arc<RwLock<Identity>>,
    sink: &Sink,
    mut rx: mpsc::UnboundedReceiver<ClientMsg>,
) -> anyhow::Result<String> {
    let server = params.server;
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
    let hello = {
        let id = identity.read().unwrap();
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            public_key: id.public_key(),
            counter: id.counter(),
            nickname: id.nickname.clone(),
            signature: id.sign_session(&keying).to_vec(),
            privilege_key: params.privilege_key,
        }
    };
    write_frame(&mut send, &hello).await?;
    match read_frame::<_, ServerMsg>(&mut recv).await? {
        ServerMsg::Welcome { session, server: info, groups, channels, users } => {
            emit(ServerEvent::Connected { session, info, groups, channels, users });
        }
        ServerMsg::Rejected(reason) => {
            let text = reason.to_string();
            emit(ServerEvent::Rejected(reason));
            return Ok(format!("rejected: {text}"));
        }
        other => bail!("unexpected first reply from server: {other:?}"),
    }

    // Control messages from the server, on their own task so reads are never cancelled midway.
    let mut reader = tokio::spawn({
        let sink = sink.clone();
        async move {
            loop {
                match read_frame::<_, ServerMsg>(&mut recv).await {
                    Ok(msg) => sink(Event::Server { server, event: ServerEvent::Message(msg) }),
                    Err(FrameError::Closed) => return "the server closed the connection".to_owned(),
                    Err(e) => return format!("connection lost: {e}"),
                }
            }
        }
    });
    // Voice packets. Playback isn't implemented yet: this is where the jitter buffer and Opus
    // decoder will plug in.
    let voice_rx = tokio::spawn({
        let conn = conn.clone();
        async move {
            while let Ok(packet) = conn.read_datagram().await {
                let _ = voice::decode_relayed(&packet);
            }
        }
    });

    let reason = loop {
        tokio::select! {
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
