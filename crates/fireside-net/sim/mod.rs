//! Real quinn connections over a simulated link, in tokio's paused time: a minute of voice takes
//! a moment to run and a busy machine doesn't change the result.

use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use fireside_net::VoiceLink;
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Endpoint, EndpointConfig, Runtime, TokioRuntime, UdpPoller};
use tokio::time::{Instant, Sleep, sleep, sleep_until};

/// IPv4 and UDP headers.
const HEADERS: usize = 28;
/// What playback has to spare: receivers hold back 40 ms.
pub const LATE: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sending {
    /// quinn's defaults, as before.
    Before,
    /// What this crate does.
    After,
}

/// Something sharing the link with voice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Load {
    None,
    /// A file, on voice's connection.
    Transfer,
    /// 30 frames a second at this bitrate, each on its own stream of voice's connection. A frame
    /// is skipped while three are unfinished.
    Video(u64),
    /// A file, on another connection that always uses quinn's defaults.
    Rival,
}

#[derive(Debug, Clone, Copy)]
pub struct Scenario {
    pub sending: Sending,
    pub speakers: usize,
    /// Per speaker, in bits per second.
    pub bitrate: u64,
    /// Of the link, each way, in bits per second.
    pub link: u64,
    pub rtt: Duration,
    /// Share of packets lost at random, each way.
    pub loss: f64,
    /// How much the link queues before it drops.
    pub buffer: Duration,
    pub load: Load,
    /// The link carries nothing for this long, starting 10 s in.
    pub outage: Duration,
    pub length: Duration,
    pub seed: u64,
}

impl Default for Scenario {
    fn default() -> Self {
        Self {
            sending: Sending::After,
            speakers: 5,
            bitrate: 64_000,
            link: 10_000_000,
            rtt: Duration::from_millis(100),
            loss: 0.0,
            buffer: Duration::from_millis(200),
            load: Load::None,
            outage: Duration::ZERO,
            length: Duration::from_secs(30),
            seed: 1,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// Voice packets offered.
    pub sent: usize,
    /// How much longer each voice packet took than an empty link would need, sorted.
    pub delays: Vec<Duration>,
    /// Bytes the load got through.
    pub load: u64,
    /// Share of packets towards the listener the link had no room for.
    pub overflow: f64,
    pub length: Duration,
}

impl Outcome {
    /// Share of all voice that arrived in time to be played.
    pub fn in_time(&self) -> f64 {
        self.delays.iter().filter(|d| **d <= LATE).count() as f64 / self.sent as f64
    }

    pub fn delivered(&self) -> f64 {
        self.delays.len() as f64 / self.sent as f64
    }

    pub fn percentile(&self, p: f64) -> Duration {
        let last = self.delays.len().saturating_sub(1);
        self.delays.get((last as f64 * p) as usize).copied().unwrap_or_default()
    }

    /// Of the load, in bits per second.
    pub fn load_rate(&self) -> f64 {
        self.load as f64 * 8.0 / self.length.as_secs_f64()
    }
}

/// xorshift64*: the same losses every run.
#[derive(Debug)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// One direction of the link: a rate, a queue that drops what doesn't fit, a delay, and loss.
#[derive(Debug)]
struct Pipe {
    rate: u64,
    delay: Duration,
    buffer: Duration,
    loss: f64,
    rng: Rng,
    /// When it has sent everything it holds.
    free: Instant,
    outage: (Instant, Instant),
    sent: usize,
    overflowed: usize,
}

impl Pipe {
    /// When a packet sent now arrives, if it does.
    fn carry(&mut self, len: usize) -> Option<Instant> {
        let now = Instant::now();
        self.sent += 1;
        let start = self.free.max(now);
        if start - now > self.buffer {
            self.overflowed += 1;
            return None;
        }
        self.free = start + Duration::from_secs_f64((len + HEADERS) as f64 * 8.0 / self.rate as f64);
        let lost = self.rng.next() < self.loss || (self.outage.0..self.outage.1).contains(&now);
        (!lost).then_some(self.free + self.delay)
    }
}

/// Packets on their way to a socket.
#[derive(Debug)]
struct Inbox {
    packets: VecDeque<(Instant, SocketAddr, Vec<u8>)>,
    timer: Pin<Box<Sleep>>,
    waker: Option<Waker>,
}

#[derive(Debug)]
struct Socket {
    addr: SocketAddr,
    pipe: Arc<Mutex<Pipe>>,
    inbox: Arc<Mutex<Inbox>>,
    peer: Arc<Mutex<Inbox>>,
}

#[derive(Debug)]
struct AlwaysWritable;

impl UdpPoller for AlwaysWritable {
    fn poll_writable(self: Pin<&mut Self>, _: &mut Context) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncUdpSocket for Socket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(AlwaysWritable)
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        let arrives = self.pipe.lock().unwrap().carry(transmit.contents.len());
        if let Some(at) = arrives {
            let mut peer = self.peer.lock().unwrap();
            peer.packets.push_back((at, self.addr, transmit.contents.to_vec()));
            if let Some(waker) = peer.waker.take() {
                waker.wake();
            }
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut inbox = self.inbox.lock().unwrap();
        loop {
            match inbox.packets.front().map(|p| p.0) {
                None => {
                    inbox.waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                Some(at) if at > Instant::now() => {
                    inbox.timer.as_mut().reset(at);
                    if inbox.timer.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                }
                Some(_) => {
                    let (_, addr, packet) = inbox.packets.pop_front().unwrap();
                    bufs[0][..packet.len()].copy_from_slice(&packet);
                    meta[0] = RecvMeta { addr, len: packet.len(), stride: packet.len(), ecn: None, dst_ip: None };
                    return Poll::Ready(Ok(1));
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.addr)
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

struct Link {
    down: Arc<Mutex<Pipe>>,
    up: Arc<Mutex<Pipe>>,
    seed: u64,
}

impl Link {
    fn new(s: &Scenario) -> Self {
        let outage = Instant::now() + Duration::from_secs(10);
        let pipe = |seed: u64| {
            Arc::new(Mutex::new(Pipe {
                rate: s.link,
                delay: s.rtt / 2,
                buffer: s.buffer,
                loss: s.loss,
                rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
                free: Instant::now(),
                outage: (outage, outage + s.outage),
                sent: 0,
                overflowed: 0,
            }))
        };
        Self { down: pipe(s.seed * 2), up: pipe(s.seed * 2 + 1), seed: s.seed }
    }

    /// A connection over this link: the server's end, then the client's.
    async fn connect(&self, port: u16, transport: quinn::TransportConfig) -> [(quinn::Connection, Endpoint); 2] {
        let made = rcgen::generate_simple_self_signed(vec!["sim".to_owned()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
        let transport = Arc::new(transport);
        let mut server_config = quinn::ServerConfig::with_single_cert(vec![made.cert.der().clone()], key).unwrap();
        server_config.transport_config(transport.clone());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(made.cert.der().clone()).unwrap();
        let mut client_config = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
        client_config.transport_config(transport);

        let addrs = [1, 2].map(|host| SocketAddr::from(([10, 0, 0, host], port)));
        let inbox = || {
            let timer = Box::pin(sleep(Duration::ZERO));
            Arc::new(Mutex::new(Inbox { packets: VecDeque::new(), timer, waker: None }))
        };
        let inboxes = [inbox(), inbox()];
        let runtime: Arc<dyn Runtime> = Arc::new(TokioRuntime);
        let endpoint = |i: usize, server: Option<quinn::ServerConfig>| {
            let mut config = EndpointConfig::default();
            let mut seed = [0; 32];
            seed[..8].copy_from_slice(&(self.seed * 4 + i as u64).to_le_bytes());
            config.rng_seed(Some(seed));
            let socket = Socket {
                addr: addrs[i],
                pipe: if i == 0 { self.down.clone() } else { self.up.clone() },
                inbox: inboxes[i].clone(),
                peer: inboxes[1 - i].clone(),
            };
            Endpoint::new_with_abstract_socket(config, server, Arc::new(socket), runtime.clone()).unwrap()
        };
        let (server, client) = (endpoint(0, Some(server_config)), endpoint(1, None));
        let connecting = client.connect_with(client_config, addrs[0], "sim").unwrap();
        let accepting = async { server.accept().await.unwrap().await.unwrap() };
        let (accepted, connected) = tokio::join!(accepting, connecting);
        [(accepted, server), (connected.unwrap(), client)]
    }
}

/// Sends a scenario's voice from the server to the client and says how it went.
pub fn run(scenario: Scenario) -> Outcome {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
    runtime.block_on(play(scenario))
}

async fn play(s: Scenario) -> Outcome {
    let link = Link::new(&s);
    let transport = match s.sending {
        Sending::Before => quinn::TransportConfig::default(),
        Sending::After => fireside_net::transport(),
    };
    let [(server, _server), (client, _client)] = link.connect(1, transport).await;
    let voice = (s.sending == Sending::After).then(|| VoiceLink::new(server.clone()));

    let start = Instant::now();
    let end = start + s.length;
    let mut tasks = Vec::new();
    let loaded = Arc::new(Mutex::new(0u64));
    // Only what arrives while voice does.
    let count = |loaded: &Arc<Mutex<u64>>, conn: quinn::Connection| {
        let loaded = loaded.clone();
        async move {
            while let Ok(mut stream) = conn.accept_uni().await {
                let loaded = loaded.clone();
                tokio::spawn(async move {
                    while let Ok(Some(chunk)) = stream.read_chunk(usize::MAX, true).await {
                        if Instant::now() < end {
                            *loaded.lock().unwrap() += chunk.bytes.len() as u64;
                        }
                    }
                });
            }
        }
    };
    let mut rival = None;
    match s.load {
        Load::None => {}
        Load::Transfer => {
            tasks.push(tokio::spawn(count(&loaded, client.clone())));
            tasks.push(tokio::spawn(transfer(server.clone())));
        }
        Load::Video(bitrate) => {
            tasks.push(tokio::spawn(count(&loaded, client.clone())));
            tasks.push(tokio::spawn(video(server.clone(), bitrate)));
        }
        Load::Rival => {
            let ends = link.connect(2, quinn::TransportConfig::default()).await;
            tasks.push(tokio::spawn(count(&loaded, ends[1].0.clone())));
            tasks.push(tokio::spawn(transfer(ends[0].0.clone())));
            rival = Some(ends);
        }
    }

    // A packet holds when it was sent, padded to the size its bitrate gives it.
    let frame = Duration::from_millis(if s.bitrate > 384_000 { 10 } else { 20 });
    let payload = 6 + (s.bitrate as f64 * frame.as_secs_f64() / 8.0) as usize;
    let mut rng = Rng(s.seed | 1 << 40);
    let mut speakers = Vec::new();
    for _ in 0..s.speakers {
        let (conn, voice) = (server.clone(), voice.clone());
        let mut at = start + frame.mul_f64(rng.next());
        speakers.push(tokio::spawn(async move {
            let mut sent = 0;
            while at < end {
                sleep_until(at).await;
                let mut packet = vec![0; payload];
                packet[..8].copy_from_slice(&((Instant::now() - start).as_nanos() as u64).to_le_bytes());
                match &voice {
                    Some(voice) => assert!(voice.send(packet.into())),
                    None => conn.send_datagram(Bytes::from(packet)).unwrap(),
                }
                sent += 1;
                at += frame;
            }
            sent
        }));
    }
    let on_the_way = s.rtt / 2 + Duration::from_secs_f64((payload + 40 + HEADERS) as f64 * 8.0 / s.link as f64);
    let delays = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::spawn({
        let delays = delays.clone();
        async move {
            while let Ok(packet) = client.read_datagram().await {
                let sent = Duration::from_nanos(u64::from_le_bytes(packet[..8].try_into().unwrap()));
                let took = Instant::now() - start - sent;
                delays.lock().unwrap().push(took.saturating_sub(on_the_way));
            }
        }
    });
    let mut sent = 0;
    for speaker in speakers {
        sent += speaker.await.unwrap();
    }
    // Long enough for whatever is still queued.
    sleep(Duration::from_secs(10)).await;
    for task in tasks {
        task.abort();
    }
    listener.abort();
    drop(rival);
    let mut delays = std::mem::take(&mut *delays.lock().unwrap());
    delays.sort();
    let down = link.down.lock().unwrap();
    let load = *loaded.lock().unwrap();
    Outcome { sent, delays, load, overflow: down.overflowed as f64 / down.sent as f64, length: s.length }
}

async fn transfer(conn: quinn::Connection) {
    let mut stream = conn.open_uni().await.unwrap();
    let chunk = Bytes::from(vec![0; 16 * 1024]);
    while stream.write_chunk(chunk.clone()).await.is_ok() {}
}

async fn video(conn: quinn::Connection, bitrate: u64) {
    let frame = Bytes::from(vec![0; (bitrate / 8 / 30) as usize]);
    let unfinished = Arc::new(tokio::sync::Semaphore::new(3));
    let mut ticks = tokio::time::interval(Duration::from_secs(1) / 30);
    loop {
        ticks.tick().await;
        let Ok(permit) = unfinished.clone().try_acquire_owned() else { continue };
        let (conn, frame) = (conn.clone(), frame.clone());
        tokio::spawn(async move {
            if let Ok(mut stream) = conn.open_uni().await
                && stream.write_chunk(frame).await.is_ok()
                && stream.finish().is_ok()
            {
                let _ = stream.stopped().await;
            }
            drop(permit);
        });
    }
}

/// A network that drops out for `length`. Of each pair, the first is about what goes to
/// the client and the second about what comes from it.
#[derive(Debug, Clone, Copy)]
pub struct Outage {
    /// When, after the start.
    pub at: Duration,
    pub length: Duration,
    pub rtt: Duration,
    pub ways: [bool; 2],
    /// Talking all along, at the end it comes from.
    pub speakers: [usize; 2],
    /// Whether that end nudges, or leaves it to QUIC.
    pub nudges: [bool; 2],
    /// Share of packets lost once it's back.
    pub loss: f64,
    pub seed: u64,
}

impl Default for Outage {
    fn default() -> Self {
        Self {
            at: Duration::from_secs(10),
            length: Duration::from_secs(10),
            rtt: Duration::from_millis(30),
            ways: [true; 2],
            speakers: [3, 1],
            nudges: [true; 2],
            loss: 0.0,
            seed: 1,
        }
    }
}

/// How long after the network was back things arrived, if they did.
#[derive(Debug, Clone, Copy, Default)]
pub struct After {
    /// What was said halfway through.
    pub said: [Option<Duration>; 2],
    /// `None` too if nobody talks.
    pub voice: [Option<Duration>; 2],
}

fn paused(work: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap().block_on(work);
}

type Ends = [(quinn::Connection, Endpoint); 2];

/// Both ends of a connection, and what they send voice through.
async fn ends(link: &Link, nudges: [bool; 2]) -> (Ends, [VoiceLink; 2]) {
    let ends = link.connect(1, fireside_net::transport()).await;
    let voice = [0, 1].map(|n| {
        let voice = VoiceLink::new(ends[n].0.clone());
        if nudges[n] { voice.nudging() } else { voice }
    });
    (ends, voice)
}

pub fn after_outage(o: Outage) -> After {
    let after = Arc::new(Mutex::new(After::default()));
    let found = after.clone();
    paused(async move {
        let link = Link::new(&Scenario { rtt: o.rtt, seed: o.seed, ..Scenario::default() });
        let start = Instant::now() + o.at;
        let back = start + o.length;
        for (pipe, cut) in [&link.down, &link.up].into_iter().zip(o.ways) {
            pipe.lock().unwrap().outage = if cut { (start, back) } else { (back, back) };
        }
        let (ends, voice) = ends(&link, o.nudges).await;
        for n in 0..2 {
            let (from, to) = (ends[n].0.clone(), ends[1 - n].0.clone());
            tokio::spawn(async move {
                sleep_until(back - o.length / 2).await;
                let mut stream = from.open_uni().await.unwrap();
                stream.write_all(b"hi").await.unwrap();
                std::future::pending::<()>().await;
            });
            let (hearing, found_said, found_voice) = (to.clone(), found.clone(), found.clone());
            tokio::spawn(async move {
                let Ok(mut stream) = to.accept_uni().await else { return };
                if stream.read_chunk(10, true).await.is_ok() {
                    found_said.lock().unwrap().said[n] = Some(Instant::now().saturating_duration_since(back));
                }
            });
            tokio::spawn(async move {
                while let Ok(packet) = hearing.read_datagram().await {
                    if packet.len() == 160 && Instant::now() > back {
                        found_voice.lock().unwrap().voice[n].get_or_insert(Instant::now() - back);
                    }
                }
            });
            for speaker in 0..o.speakers[n] {
                let voice = voice[n].clone();
                tokio::spawn(async move {
                    sleep(Duration::from_millis(speaker as u64 * 7)).await;
                    loop {
                        voice.send(Bytes::from(vec![1; 160]));
                        sleep(Duration::from_millis(20)).await;
                    }
                });
            }
        }
        sleep_until(back).await;
        for pipe in [&link.down, &link.up] {
            pipe.lock().unwrap().loss = o.loss;
        }
        sleep(Duration::from_secs(40)).await;
    });
    *after.lock().unwrap()
}

/// How many datagrams an end sends in the five minutes after the other's last answer, if it doesn't give up
/// the connection.
pub fn nudges_without_an_answer() -> u64 {
    let total = Arc::new(Mutex::new(0));
    let sum = total.clone();
    paused(async move {
        let link = Link::new(&Scenario::default());
        let mut transport = fireside_net::transport();
        transport.max_idle_timeout(None);
        let [(server, _s), (_client, _c)] = link.connect(1, transport).await;
        let _voice = VoiceLink::new(server.clone()).nudging();
        sleep(Duration::from_secs(5)).await;
        let cut = Instant::now();
        link.down.lock().unwrap().outage = (cut, cut + Duration::from_secs(3600));
        server.send_datagram(Bytes::from_static(&[0; 50])).unwrap();
        sleep(Duration::from_secs(300)).await;
        assert!(server.close_reason().is_none());
        *sum.lock().unwrap() = server.stats().frame_tx.datagram;
    });
    *total.lock().unwrap()
}

/// How many packets both ends send in five minutes, in which the client says something `exchanges`
/// times and the server answers.
pub fn packets_in_five_minutes(rtt: Duration, exchanges: u32, nudges: bool) -> usize {
    let total = Arc::new(Mutex::new(0));
    let sum = total.clone();
    paused(async move {
        let link = Link::new(&Scenario { rtt, ..Scenario::default() });
        let ([(server, _s), (client, _c)], _voice) = ends(&link, [nudges; 2]).await;
        tokio::spawn(async move {
            while let Ok((mut send, mut recv)) = server.accept_bi().await {
                let _ = recv.read_to_end(10).await;
                let _ = send.write_all(b"yes").await;
                let _ = send.finish();
            }
        });
        let end = Instant::now() + Duration::from_secs(300);
        for _ in 0..exchanges {
            let (mut send, mut recv) = client.open_bi().await.unwrap();
            send.write_all(b"well?").await.unwrap();
            send.finish().unwrap();
            assert_eq!(recv.read_to_end(10).await.unwrap(), b"yes");
            sleep(Duration::from_secs(300) / (exchanges + 1)).await;
        }
        sleep_until(end).await;
        *sum.lock().unwrap() = link.down.lock().unwrap().sent + link.up.lock().unwrap().sent;
    });
    *total.lock().unwrap()
}
