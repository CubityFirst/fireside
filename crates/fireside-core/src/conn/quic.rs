//! The native transport: QUIC, with the server's certificate pinned by fingerprint and the
//! identity's signature bound to the TLS session.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use fireside_net::VoiceLink;
use fireside_proto::voice::NUDGES_SINCE;
use fireside_proto::{AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, ClientMsg, DEFAULT_PORT, TLS_SERVER_NAME, write_frame};
use hickory_resolver::proto::rr::{RData, rdata::SRV};
use tokio::sync::mpsc;

use super::{AbortOnDrop, End, Params, Reply, Stage};
use crate::rt;
use crate::{Event, ServerEvent, Shared};

/// Per-address QUIC handshake budget.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

/// How long an address has to answer before the next one is tried beside it. What RFC 8305 (Happy
/// Eyeballs) recommends.
const HEAD_START: Duration = Duration::from_millis(250);

/// Where a server may be: each host's addresses, best host first. There's one host, or as many as
/// there are SRV records.
type Hosts = Vec<Vec<SocketAddr>>;

/// Resolves `host:port` directly. A bare domain name (an invite without a port) uses its
/// `_fireside._udp.<host>` SRV records if it has any, and `<host>:DEFAULT_PORT` otherwise.
async fn resolve(address: &str) -> anyhow::Result<Hosts> {
    let direct = if address.contains(':') {
        address.to_owned()
    } else {
        if let Some(hosts) = resolve_srv(address.trim_end_matches('.')).await? {
            return Ok(hosts);
        }
        format!("{address}:{DEFAULT_PORT}")
    };
    let addrs: Vec<SocketAddr> =
        tokio::net::lookup_host(&direct).await.with_context(|| format!("couldn't resolve {direct}"))?.collect();
    if addrs.is_empty() {
        bail!("{direct} has no addresses");
    }
    Ok(vec![addrs])
}

/// `None` when `host` has no Fireside SRV records (or the lookup failed), so the caller falls
/// back to the default port.
async fn resolve_srv(host: &str) -> anyhow::Result<Option<Hosts>> {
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
    let mut hosts = Hosts::new();
    for srv in records.iter().filter(|srv| !srv.target.is_root()) {
        // Keep the trailing dot: the target is absolute, so DNS search suffixes mustn't apply.
        let target = srv.target.to_ascii();
        match tokio::net::lookup_host((target.as_str(), srv.port)).await {
            Ok(found) => hosts.push(found.collect()),
            Err(e) => tracing::debug!("SRV target {target} for {host} didn't resolve: {e}"),
        }
    }
    if hosts.iter().all(Vec::is_empty) {
        bail!("none of {host}'s SRV targets resolved");
    }
    Ok(Some(hosts))
}

/// A server that answered. Nothing has been said to it yet but the TLS handshake, which says nothing
/// about the person.
struct Reached {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    /// Of the certificate this address showed.
    fingerprint: Option<String>,
}

/// Connects to one address, which has to show the certificate `pinned`, if any.
async fn reach(addr: SocketAddr, pinned: Option<String>) -> anyhow::Result<Reached> {
    let (config, seen) = crate::tls::client_config(pinned)?;
    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
    let couldnt = || format!("couldn't reach {addr}");
    let endpoint = quinn::Endpoint::client(bind).with_context(couldnt)?;
    let connecting = endpoint.connect_with(config, addr, TLS_SERVER_NAME).with_context(couldnt)?;
    match rt::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok(conn)) => {
            let fingerprint = seen.lock().unwrap().clone();
            Ok(Reached { endpoint, conn, fingerprint })
        }
        Ok(Err(e)) if wrong_certificate(&e) => {
            bail!(
                "{} (it may have been reinstalled, or someone is intercepting the connection)",
                crate::FINGERPRINT_MISMATCH
            )
        }
        Ok(Err(e)) => Err(e).with_context(couldnt),
        Err(_) => bail!("couldn't reach {addr}: timed out"),
    }
}

fn wrong_certificate(e: &impl std::fmt::Display) -> bool {
    e.to_string().contains(crate::FINGERPRINT_MISMATCH)
}

/// Connects to the first of a host's addresses to answer. Each is tried once the one before it has
/// failed or had its [`HEAD_START`]: names like `localhost` often resolve to IPv6 first while the
/// server only listens on IPv4, and such an address doesn't fail, it just never answers.
///
/// The others are dropped before this returns, which closes them. As when they're tried in turn, the
/// wrong certificate at one rules out those after it, though not those before it, which may only be
/// slow. The error is that of the last address tried.
async fn first_to_answer(addrs: Vec<SocketAddr>, pinned: &Option<String>) -> anyhow::Result<Reached> {
    type Attempt = Pin<Box<dyn Future<Output = anyhow::Result<Reached>> + Send>>;
    // Each with its place among the addresses, in that order.
    let mut waiting: VecDeque<(usize, SocketAddr)> = addrs.into_iter().enumerate().collect();
    let mut trying: Vec<(usize, Attempt)> = Vec::new();
    let mut failed: Option<(usize, anyhow::Error)> = None;
    loop {
        if let Some((place, addr)) = waiting.pop_front() {
            trying.push((place, Box::pin(reach(addr, pinned.clone()))));
        } else if trying.is_empty() {
            return Err(failed.map_or_else(|| anyhow!("no addresses"), |(_, e)| e));
        }
        let answer = poll_fn(|cx| {
            let done = trying.iter_mut().enumerate().find_map(|(i, (_, attempt))| match attempt.as_mut().poll(cx) {
                Poll::Ready(result) => Some((i, result)),
                Poll::Pending => None,
            });
            done.map_or(Poll::Pending, Poll::Ready)
        });
        let (i, result) = tokio::select! {
            answer = answer => answer,
            () = rt::sleep(HEAD_START), if !waiting.is_empty() => continue,
        };
        let (place, _) = trying.remove(i);
        let e = match result {
            Ok(reached) => return Ok(reached),
            Err(e) => e,
        };
        if wrong_certificate(&e) {
            trying.truncate(i);
            waiting.clear();
        }
        if failed.as_ref().is_none_or(|(last, _)| *last < place) {
            failed = Some((place, e));
        }
    }
}

/// Runs until the connection ends. Returns why, for display.
pub(super) async fn serve(
    params: Params,
    shared: &Arc<Shared>,
    rx: mpsc::UnboundedReceiver<ClientMsg>,
    uid: fireside_identity::Uid,
    stage: &Stage,
) -> anyhow::Result<String> {
    let hosts = resolve(&params.address).await?;
    serve_at(hosts, params, shared, rx, uid, stage).await
}

/// [`serve`], for a server that's at one of `hosts`.
async fn serve_at(
    hosts: Hosts,
    params: Params,
    shared: &Arc<Shared>,
    mut rx: mpsc::UnboundedReceiver<ClientMsg>,
    uid: fireside_identity::Uid,
    stage: &Stage,
) -> anyhow::Result<String> {
    let server = params.server;
    let sink = &shared.sink;
    let emit = |event| sink(Event::Server { server, event });

    // An SRV record's host is only a stand-in for those before it, so it isn't tried beside them.
    let mut reached = Err(anyhow!("couldn't reach {}", params.address));
    for addrs in hosts.into_iter().filter(|addrs| !addrs.is_empty()) {
        reached = first_to_answer(addrs, &params.fingerprint).await;
        if reached.as_ref().map_or_else(wrong_certificate, |_| true) {
            break;
        }
    }
    let Reached { endpoint, conn, fingerprint } = reached?;
    let alpn = conn.handshake_data().and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok());
    if alpn.and_then(|d| d.protocol).as_deref() == Some(fireside_proto::LEGACY_ALPN) {
        conn.close(0u32.into(), b"too old");
        bail!("{}", super::too_old_server(None));
    }
    if params.fingerprint.is_none()
        && let Some(fp) = fingerprint
    {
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
    let link = datagrams(&conn, version);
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

/// What sends `conn`'s datagrams to a server of `version`.
fn datagrams(conn: &quinn::Connection, version: u32) -> VoiceLink {
    let link = VoiceLink::new(conn.clone());
    if version >= NUDGES_SINCE { link.nudging() } else { link }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::collections::hash_map::Entry;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use fireside_proto::read_frame;
    use tokio::net::UdpSocket;
    use tokio::time::Instant;

    use super::super::tests::{core, welcome};
    use super::*;

    /// What a server saw of those who connected.
    #[derive(Default)]
    struct Seen {
        /// Finished the TLS handshake.
        connected: AtomicUsize,
        /// Then sent something: a stream or a datagram.
        spoke: AtomicUsize,
        /// Said who they are. They're let in.
        signed_in: AtomicUsize,
        /// Hung up without a word.
        left: AtomicUsize,
    }

    impl Seen {
        fn counts(&self) -> [usize; 4] {
            [&self.connected, &self.spoke, &self.signed_in, &self.left].map(|n| n.load(Ordering::SeqCst))
        }
    }

    struct Server {
        addr: SocketAddr,
        fingerprint: String,
        seen: Arc<Seen>,
        _accepting: AbortOnDrop,
    }

    fn server() -> Server {
        let (endpoint, fingerprint) = crate::voice::tests::server();
        let addr = endpoint.local_addr().unwrap();
        let seen = Arc::new(Seen::default());
        let accepting = rt::spawn({
            let seen = seen.clone();
            async move {
                while let Some(incoming) = endpoint.accept().await {
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        let Ok(conn) = incoming.await else { return };
                        seen.connected.fetch_add(1, Ordering::SeqCst);
                        // A stream, or nothing if it was something else or they're gone.
                        let said = tokio::select! {
                            stream = conn.accept_bi() => stream.map(Some),
                            datagram = conn.read_datagram() => datagram.map(|_| None),
                            stream = conn.accept_uni() => stream.map(|_| None),
                        };
                        let count = if said.is_ok() { &seen.spoke } else { &seen.left };
                        count.fetch_add(1, Ordering::SeqCst);
                        let Ok(Some((mut send, mut recv))) = said else { return };
                        let Ok(ClientMsg::Hello { .. }) = read_frame(&mut recv).await else { return };
                        seen.signed_in.fetch_add(1, Ordering::SeqCst);
                        write_frame(&mut send, &welcome(Vec::new())).await.unwrap();
                        while read_frame::<_, ClientMsg>(&mut recv).await.is_ok() {}
                    });
                }
            }
        });
        Server { addr, fingerprint, seen, _accepting: AbortOnDrop(accepting) }
    }

    /// An older one would be slower to notice that the network is back.
    #[tokio::test]
    async fn only_a_server_that_nudges_too_is_nudged() {
        let server = server();
        let Reached { conn, .. } = first_to_answer(vec![server.addr], &Some(server.fingerprint.clone())).await.unwrap();
        assert!(!datagrams(&conn, NUDGES_SINCE - 1).nudges());
        assert!(datagrams(&conn, NUDGES_SINCE).nudges());
    }

    /// An address that never answers.
    async fn dead() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    }

    /// The way to a server over a worse network.
    struct Relay {
        addr: SocketAddr,
        /// What has passed through, either way.
        bytes: Arc<AtomicUsize>,
        _passing: AbortOnDrop,
    }

    /// The way to `server` through which packets take `delay` each way, except for the `lost` in a
    /// hundred that never arrive.
    async fn far(server: SocketAddr, delay: Duration, lost: u32) -> Relay {
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = front.local_addr().unwrap();
        // Fixed, so that a run can be repeated.
        let dice = Arc::new(Mutex::new(0x9e37_79b9_7f4a_7c15u64 ^ u64::from(addr.port())));
        let bytes = Arc::new(AtomicUsize::new(0));
        let passed = bytes.clone();
        let (under_way, mut arriving) = mpsc::unbounded_channel::<(Instant, Vec<u8>, Arc<UdpSocket>, SocketAddr)>();
        let pass = move |data: Vec<u8>, from: Arc<UdpSocket>, to: SocketAddr| {
            passed.fetch_add(data.len(), Ordering::Relaxed);
            let mut state = dice.lock().unwrap();
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            if (*state >> 32) as u32 % 100 >= lost {
                let _ = under_way.send((Instant::now() + delay, data, from, to));
            }
        };
        // One at a time, so none overtakes another.
        tokio::spawn(async move {
            while let Some((due, data, from, to)) = arriving.recv().await {
                tokio::time::sleep_until(due).await;
                let _ = from.send_to(&data, to).await;
            }
        });
        let relay = rt::spawn(async move {
            let mut clients: HashMap<SocketAddr, (Arc<UdpSocket>, AbortOnDrop)> = HashMap::new();
            let mut buf = vec![0; 2048];
            loop {
                // Windows reports a client that has gone as an error here.
                let Ok((len, client)) = front.recv_from(&mut buf).await else { continue };
                let (socket, _) = match clients.entry(client) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(new) => {
                        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                        let (back, front, pass) = (socket.clone(), front.clone(), pass.clone());
                        let returning = rt::spawn(async move {
                            let mut buf = vec![0; 2048];
                            loop {
                                let Ok((len, _)) = back.recv_from(&mut buf).await else { continue };
                                pass(buf[..len].to_vec(), front.clone(), client);
                            }
                        });
                        new.insert((socket, AbortOnDrop(returning)))
                    }
                };
                pass(buf[..len].to_vec(), socket.clone(), server);
            }
        });
        Relay { addr, bytes, _passing: AbortOnDrop(relay) }
    }

    const MS: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn an_address_that_never_answers_doesnt_hold_up_the_next() {
        let (_socket, dead) = dead().await;
        let server = server();
        let start = Instant::now();
        let reached = first_to_answer(vec![dead, server.addr], &None).await.unwrap();
        assert_eq!(reached.conn.remote_address(), server.addr);
        assert_eq!(reached.fingerprint.as_ref(), Some(&server.fingerprint));
        assert!(start.elapsed() < CONNECT_TIMEOUT / 2, "{:?}", start.elapsed());
        // The other way round, or alone, it's the only one tried.
        for addrs in [vec![server.addr, dead], vec![server.addr]] {
            let start = Instant::now();
            let reached = first_to_answer(addrs, &Some(server.fingerprint.clone())).await.unwrap();
            assert_eq!(reached.conn.remote_address(), server.addr);
            assert!(start.elapsed() < CONNECT_TIMEOUT / 2);
        }
    }

    /// Time stands still but for what's waited for, so these take none.
    #[tokio::test(start_paused = true)]
    async fn with_no_answer_at_all_it_gives_up_sooner_than_in_turn() {
        let (_a, first) = dead().await;
        let (_b, second) = dead().await;
        let (_c, third) = dead().await;
        let start = Instant::now();
        let e = first_to_answer(vec![first, second, third], &None).await.err().unwrap();
        assert_eq!(format!("{e:#}"), format!("couldn't reach {third}: timed out"));
        let took = start.elapsed();
        assert!(took >= CONNECT_TIMEOUT && took < CONNECT_TIMEOUT + HEAD_START * 3, "{took:?}");
        // One gets as long as ever.
        let start = Instant::now();
        assert!(first_to_answer(vec![first], &None).await.is_err());
        assert!(start.elapsed() >= CONNECT_TIMEOUT && start.elapsed() < CONNECT_TIMEOUT + HEAD_START);
    }

    /// Signs in to a server with two ways to it, `first` ms and `second` ms each way. With `both`,
    /// the client looks away until both have finished their handshake. Returns how many of them it
    /// then hung up on.
    async fn sign_in_by_two_ways(name: &str, first: u32, second: u32, both: bool) -> usize {
        let server = server();
        let first = far(server.addr, MS * first, 0).await;
        let second = far(server.addr, MS * second, 0).await;
        let (shared, events) = core(name);
        let uid = shared.identity.read().unwrap().uid();
        let params =
            Params { server: 1, address: String::new(), fingerprint: None, privilege_key: None, sign_in: None };
        let (tx, rx) = mpsc::unbounded_channel();
        let running = {
            let shared = shared.clone();
            tokio::spawn(async move {
                let stage = Stage::default();
                let mut serving =
                    Box::pin(serve_at(vec![vec![first.addr, second.addr]], params, &shared, rx, uid, &stage));
                if both {
                    // Quinn carries on by itself while nobody polls this.
                    assert!(rt::timeout(HEAD_START + MS * 50, &mut serving).await.is_err());
                    tokio::time::sleep(MS * 700).await;
                }
                serving.await
            })
        };
        let heard = tokio::task::spawn_blocking(move || {
            let next = || events.recv_timeout(CONNECT_TIMEOUT).unwrap();
            (next(), next(), events)
        });
        let (learned, connected, events) = heard.await.unwrap();
        assert!(matches!(learned, ServerEvent::FingerprintLearned(f) if f == server.fingerprint));
        assert!(matches!(connected, ServerEvent::Connected { .. }));
        // Long enough for whatever the other one had on its way.
        tokio::time::sleep(MS * 800).await;
        let [connected, spoke, signed_in, left] = server.seen.counts();
        assert_eq!((spoke, signed_in), (1, 1), "{name}");
        assert_eq!(connected, 1 + left, "{name}: the other one is still open");
        drop(tx);
        running.await.unwrap().unwrap();
        assert!(events.try_recv().is_err());
        let _ = std::fs::remove_dir_all(&shared.paths.dir);
        left
    }

    /// The server may hear from both, but the one that isn't used hangs up without a word about who
    /// called.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn only_one_connection_ever_signs_in() {
        // The second starts 250 ms in, so they answer at about the same time.
        let close = (0..12).map(|n| {
            tokio::spawn(async move {
                sign_in_by_two_ways(&format!("two-ways-{n}"), 125 + n * 3, 10, false).await;
            })
        });
        let close: Vec<_> = close.collect();
        let both = [(200, 50), (160, 100)].map(|(first, second)| {
            tokio::spawn(async move {
                let name = format!("two-ways-both-{first}");
                assert_eq!(
                    sign_in_by_two_ways(&name, first, second, true).await,
                    1,
                    "{name}: both should have got through"
                );
            })
        });
        for round in close.into_iter().chain(both) {
            round.await.unwrap();
        }
    }

    /// Up to 600 ms there and back.
    #[tokio::test]
    async fn a_slow_address_is_still_reached() {
        let server = server();
        for delay in [100, 200, 300] {
            let slow = far(server.addr, MS * delay, 0).await;
            let (_socket, dead) = dead().await;
            for addrs in [vec![slow.addr], vec![slow.addr, dead], vec![dead, slow.addr]] {
                let reached = first_to_answer(addrs, &None).await.unwrap();
                assert_eq!(reached.conn.remote_address(), slow.addr);
            }
        }
    }

    #[tokio::test]
    async fn the_wrong_certificate_rules_out_what_comes_after_it() {
        let (right, wrong) = (server(), server());
        let pinned = Some(right.fingerprint.clone());
        let slow = far(right.addr, MS * 200, 0).await;
        let (_socket, dead) = dead().await;
        // It answers long before the one ahead of it, which is who we're looking for.
        let reached = first_to_answer(vec![slow.addr, wrong.addr], &pinned).await.unwrap();
        assert_eq!(reached.conn.remote_address(), slow.addr);
        assert_eq!(reached.fingerprint, pinned);
        for addrs in [vec![wrong.addr], vec![wrong.addr, right.addr], vec![dead, wrong.addr, right.addr]] {
            let e = first_to_answer(addrs, &pinned).await.err().unwrap();
            assert!(wrong_certificate(&e), "{e:#}");
        }
        assert_eq!(wrong.seen.counts(), [0; 4], "it got through a handshake");
    }

    #[tokio::test]
    async fn stopping_while_it_connects_leaves_nothing_behind() {
        let server = server();
        let first = far(server.addr, MS * 150, 0).await;
        let second = far(server.addr, MS * 150, 0).await;
        for after in [100, 280, 400, 500] {
            let trying = first_to_answer(vec![first.addr, second.addr], &None);
            drop(rt::timeout(MS * after, trying).await);
        }
        tokio::time::sleep(MS * 800).await;
        let [connected, spoke, _, left] = server.seen.counts();
        assert_eq!((spoke, left), (0, connected));
    }

    /// How long signing in takes with these addresses in front of the server's own, and what it
    /// costs. `slow` is how long a way takes there and back, and how many in a hundred packets it
    /// loses. With `only`, the server's own address is another way like it.
    async fn time_way(what: &str, runs: usize, dead_ones: usize, slow: Option<(u32, u32)>, only: bool) {
        let server = server();
        let (mut addrs, mut open, mut relays) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..dead_ones {
            let (socket, addr) = dead().await;
            open.push(socket);
            addrs.push(addr);
        }
        if let Some((there_and_back, lost)) = slow {
            for _ in 0..=usize::from(only) {
                let relay = far(server.addr, MS * there_and_back / 2, lost).await;
                addrs.push(relay.addr);
                relays.push(relay);
            }
        }
        if !only {
            addrs.push(server.addr);
        }
        let (mut took, mut failed) = (Vec::new(), 0);
        for _ in 0..runs {
            let (shared, events) = core("time-connecting");
            let uid = shared.identity.read().unwrap().uid();
            let params =
                Params { server: 1, address: String::new(), fingerprint: None, privilege_key: None, sign_in: None };
            let (tx, rx) = mpsc::unbounded_channel();
            let (hosts, start) = (vec![addrs.clone()], Instant::now());
            let running = tokio::spawn(async move {
                let e = serve_at(hosts, params, &shared, rx, uid, &Stage::default()).await.err()?;
                Some((e, start.elapsed()))
            });
            let heard = tokio::task::spawn_blocking(move || {
                while let Ok(event) = events.recv_timeout(CONNECT_TIMEOUT * 4) {
                    if let ServerEvent::Connected { .. } = event {
                        return start.elapsed();
                    }
                }
                Duration::MAX
            });
            if only && slow.is_none() {
                took.push(running.await.unwrap().unwrap().1);
                failed += 1;
                continue;
            }
            took.push(heard.await.unwrap());
            drop(tx);
            failed += usize::from(running.await.unwrap().is_some());
        }
        took.sort_unstable();
        let [handshakes, _, signed_in, _] = server.seen.counts();
        let bytes: Vec<_> = relays.iter().map(|r| r.bytes.load(Ordering::Relaxed) / runs).collect();
        println!(
            "{what}: median {:?}, worst {:?}; in {runs} runs {failed} failed, {handshakes} handshakes, \
             {signed_in} sign-ins; bytes each over slow ways {bytes:?}",
            took[runs / 2],
            took[runs - 1],
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "a timing"]
    async fn time_connecting() {
        // Nearly all of it is waiting, so they can share the time.
        tokio::join!(
            time_way("one address", 10, 0, None, false),
            time_way("a dead one first", 5, 1, None, false),
            time_way("two dead ones first", 3, 2, None, false),
            time_way("two, both dead", 3, 2, None, true),
            time_way("a first one 200 ms away", 10, 0, Some((200, 0)), false),
            time_way("a first one 600 ms away", 10, 0, Some((600, 0)), false),
            time_way("two, both 200 ms away", 5, 0, Some((200, 0)), true),
            time_way("two, both 400 ms away", 5, 0, Some((400, 0)), true),
            time_way("two, both 600 ms away", 5, 0, Some((600, 0)), true),
            time_way("a first one that loses 3 in 10", 15, 0, Some((40, 30)), false),
            time_way("two that both lose 3 in 10", 10, 0, Some((40, 30)), true),
        );
    }
}
