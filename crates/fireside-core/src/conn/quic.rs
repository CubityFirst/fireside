//! The native transport: QUIC, with the server's certificate pinned by fingerprint and the
//! identity's signature bound to the TLS session.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use fireside_proto::{AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, ClientMsg, DEFAULT_PORT, TLS_SERVER_NAME, write_frame};
use hickory_resolver::proto::rr::{RData, rdata::SRV};
use tokio::sync::mpsc;

use super::{AbortOnDrop, End, Params, Reply, Stage};
use crate::rt;
use crate::{Event, ServerEvent, Shared};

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
    stage: &Stage,
) -> anyhow::Result<String> {
    let server = params.server;
    let sink = &shared.sink;
    let emit = |event| sink(Event::Server { server, event });

    let addrs = resolve(&params.address).await?;

    let pinned = params.fingerprint.is_some();
    let (config, seen) = crate::tls::client_config(params.fingerprint.clone())?;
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
            Ok(Err(e)) if e.to_string().contains(crate::FINGERPRINT_MISMATCH) => {
                bail!(
                    "{} (it may have been reinstalled, or someone is intercepting the connection)",
                    crate::FINGERPRINT_MISMATCH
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
    write_frame(&mut send, &super::hello(shared, uid, &keying, &params)?).await?;
    let welcome = match super::read_reply(&mut recv, shared, server, uid, stage).await? {
        Reply::Welcomed(welcome) => *welcome,
        Reply::Ended(reason) => return Ok(reason),
    };
    let (my_session, version) = (welcome.session, welcome.version);
    // Pictures and files go on streams of their own, apart from the chat, if the server has them.
    let has_bulk = version >= fireside_proto::bulk::SINCE;
    let (uploads, uploads_rx) = mpsc::unbounded_channel();
    let bulk_tx = has_bulk.then(|| AbortOnDrop(rt::spawn(super::bulk::send(conn.clone(), uploads_rx))));
    let uploads = has_bulk.then_some(uploads);
    // All of the connection's datagrams: voice, and the sound of a screen share.
    let link = fireside_net::VoiceLink::new(conn.clone());
    let (links, (out, internal_rx)) =
        welcome.start(&mut send, shared, server, link.clone(), uid, stage, uploads).await?;
    // Screen sharing: registered for this connection's life, frames on their own task.
    let video = stage.if_wanted(|| shared.video.connected(server, link, my_session, out.control.clone()));
    // The receivers are aborted however this function exits, as [`super::run`]'s reader is: what
    // comes over a connection that's gone mustn't reach the one that replaces it.
    let video_rx = AbortOnDrop(rt::spawn(crate::video::receive(conn.clone(), shared.video.clone(), server)));
    let bulk_rx = has_bulk.then(|| {
        let (shared, out) = (shared.clone(), out.clone());
        let deliver = move |msg| super::deliver(&shared, server, uid, msg, &out);
        AbortOnDrop(rt::spawn(super::bulk::receive(conn.clone(), deliver)))
    });
    // Voice packets: played by the audio engine, and they drive the speaking indicators.
    let voice_rx = AbortOnDrop(rt::spawn(super::receive_voice(
        {
            let conn = conn.clone();
            move || {
                let conn = conn.clone();
                async move { conn.read_datagram().await.ok() }
            }
        },
        shared.clone(),
        server,
    )));

    let end = super::run(&mut send, recv, shared, server, version, uid, &mut rx, (out, internal_rx)).await;
    drop((voice_rx, video_rx, bulk_rx, bulk_tx));
    let reason = match end? {
        End::Closed => {
            drop((links, video));
            // Closing throws away whatever is still on its way, like what was sent just before an
            // identity switch. So say that was all, and let the server read it and hang up.
            let _ = send.finish();
            let _ = crate::rt::timeout(super::LAST_WORDS, conn.closed()).await;
            conn.close(0u32.into(), b"bye");
            "disconnected".to_owned()
        }
        End::Lost(reason) => {
            // If only the control stream ended, the wait below would last as long as the server keeps
            // the connection.
            conn.close(0u32.into(), b"lost");
            reason
        }
    };
    endpoint.wait_idle().await;
    Ok(reason)
}
