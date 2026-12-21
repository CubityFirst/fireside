//! The native transport: QUIC, with the server's certificate pinned by fingerprint and the
//! identity's signature bound to the TLS session.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, ClientMsg, DEFAULT_PORT, SessionId, TLS_SERVER_NAME, voice, write_frame,
};
use hickory_resolver::proto::rr::{RData, rdata::SRV};
use tokio::sync::mpsc;

use super::{End, Params, Reply};
use crate::{Event, ServerEvent, ServerId, Shared};

/// Someone counts as speaking until this long after their last voice packet.
const SPEAKING_HOLD: Duration = Duration::from_millis(300);

/// Per-address QUIC handshake budget.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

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

/// Runs until the connection ends. Returns why, for display.
pub(super) async fn serve(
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
        match crate::rt::timeout(CONNECT_TIMEOUT, connecting).await {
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
    let alpn = conn.handshake_data().and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok());
    if alpn.and_then(|d| d.protocol).as_deref() == Some(fireside_proto::LEGACY_ALPN) {
        conn.close(0u32.into(), b"too old");
        bail!("{}", super::too_old_server(None));
    }
    if !pinned && let Some(fp) = seen.lock().unwrap().clone() {
        emit(ServerEvent::FingerprintLearned(fp));
    }

    // Handshake: one round trip, identity bound to this TLS session.
    let (mut send, mut recv) = conn.open_bi().await?;
    let mut keying = [0u8; AUTH_EXPORTER_LEN];
    conn.export_keying_material(&mut keying, AUTH_EXPORTER_LABEL, b"")
        .map_err(|_| anyhow!("TLS keying material export failed"))?;
    write_frame(&mut send, &super::hello(shared, uid, &keying, params.privilege_key)?).await?;
    let welcome = match super::read_reply(&mut recv, shared, server, closed).await? {
        Reply::Welcomed(welcome) => welcome,
        Reply::Ended(reason) => return Ok(reason),
    };
    let my_session = welcome.session;
    shared.audio.connected(server, conn.clone(), my_session, &welcome.channels, &welcome.users, shared.self_voice());
    // Unregisters from voice routing however this function exits, aborts included.
    let _voice = VoiceGuard { shared: shared.clone(), server, conn: conn.stable_id() };
    let (internal_tx, internal_rx) = welcome.start(&mut send, shared, server, conn.stable_id(), uid).await?;
    let _dms = crate::dm::LinkGuard { shared: shared.clone(), server, conn: conn.stable_id() };
    // Screen sharing: registered for this connection's life, frames on their own task.
    let _video = shared.video.connected(server, conn.clone(), my_session, internal_tx.clone());
    let video_rx = tokio::spawn(crate::video::receive(conn.clone(), shared.video.clone(), server));
    // Voice packets: played by the audio engine, and they drive the speaking indicators.
    let voice_rx = tokio::spawn(receive_voice(conn.clone(), shared.clone(), server));

    let end = super::run(&mut send, recv, shared, server, uid, &mut rx, (internal_tx, internal_rx)).await;
    voice_rx.abort();
    video_rx.abort();
    let reason = match end? {
        End::Closed => {
            conn.close(0u32.into(), b"bye");
            "disconnected".to_owned()
        }
        End::Lost(reason) => reason,
    };
    endpoint.wait_idle().await;
    Ok(reason)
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
