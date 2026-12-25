//! The browser transport: WebTransport to the server's UDP port.
//!
//! A browser can't pin a self-signed certificate or reach TLS keying material, so:
//!
//! 1. The client fetches `/api/info` from the server's site over ordinary HTTPS, which says where
//!    WebTransport is and the hashes of the certificates it presents. The site's invite link
//!    carries the same certificate fingerprint the app pins, so a bookmark pinned by the app (or by
//!    an earlier visit) is checked against it.
//! 2. It opens WebTransport with `serverCertificateHashes`, then one bidirectional stream: the
//!    control stream, as in the app.
//! 3. It asks for a nonce ([`ClientMsg::Challenge`]) and signs it, bound to the domain of the site
//!    it fetched `/api/info` from ([`fireside_proto::web_auth_material`]), in its `Hello`.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use fireside_proto::video::read_relayed;
use fireside_proto::{ClientMsg, ServerMsg, read_frame, web_auth_material, write_frame};
use futures_util::FutureExt;
use js_sys::{Object, Reflect, Uint8Array};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{ReadableStreamDefaultReader, WritableStreamDefaultWriter};

use super::{End, Params, Reply, Stage};
use crate::rt;
use crate::{Event, ServerEvent, Shared};

/// Budget for opening the session and for each handshake step.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The parts of the site's `/api/info` the client needs.
#[derive(Debug, Deserialize)]
struct Info {
    /// `https://host:port/fireside`.
    webtransport: String,
    /// Hex SHA-256 of each certificate WebTransport may present.
    #[serde(default)]
    cert_hashes: Vec<String>,
    /// The domain the server checks `Hello` against.
    domain: String,
    /// The app's invite link, with the certificate fingerprint it pins.
    #[serde(default)]
    invite: String,
    /// The server's protocol version.
    #[serde(default)]
    protocol_version: Option<u32>,
}

#[wasm_bindgen]
extern "C" {
    /// <https://developer.mozilla.org/docs/Web/API/WebTransport>. Bound here because web-sys only
    /// has it behind `--cfg web_sys_unstable_apis`.
    type WebTransport;

    #[wasm_bindgen(catch, constructor)]
    fn new(url: &str, options: &Object) -> Result<WebTransport, JsValue>;

    #[wasm_bindgen(method, getter)]
    fn ready(this: &WebTransport) -> js_sys::Promise;

    #[wasm_bindgen(method, getter)]
    fn closed(this: &WebTransport) -> js_sys::Promise;

    #[wasm_bindgen(method, getter, js_name = incomingUnidirectionalStreams)]
    fn incoming_unidirectional_streams(this: &WebTransport) -> web_sys::ReadableStream;

    #[wasm_bindgen(method, js_name = createBidirectionalStream)]
    fn create_bidirectional_stream(this: &WebTransport) -> js_sys::Promise;

    #[wasm_bindgen(method)]
    fn close(this: &WebTransport);

    #[wasm_bindgen(method, getter)]
    fn datagrams(this: &WebTransport) -> Datagrams;

    type BidirectionalStream;

    #[wasm_bindgen(method, getter)]
    fn readable(this: &BidirectionalStream) -> web_sys::ReadableStream;

    #[wasm_bindgen(method, getter)]
    fn writable(this: &BidirectionalStream) -> web_sys::WritableStream;

    /// <https://developer.mozilla.org/docs/Web/API/WebTransportDatagramDuplexStream>
    type Datagrams;

    #[wasm_bindgen(method, getter, js_name = readable)]
    fn datagrams_readable(this: &Datagrams) -> web_sys::ReadableStream;

    #[wasm_bindgen(method, getter, js_name = writable)]
    fn datagrams_writable(this: &Datagrams) -> web_sys::WritableStream;
}

/// Where the microphone's datagrams go in the browser: the session's datagram stream.
#[derive(Clone)]
pub(crate) struct VoiceLink {
    pub id: usize,
    writer: WritableStreamDefaultWriter,
}

thread_local! {
    /// Swallows a write's rejection once the session has closed; the reader notices the close.
    static IGNORE: Closure<dyn FnMut(JsValue)> = Closure::new(|_| {});
}

/// Datagrams that may wait past the writer's own (tiny) queue before frames are dropped: a
/// busy page sends a few at once, but a stuck connection shouldn't build up delay.
const VOICE_BACKLOG: f64 = 8.0;

impl VoiceLink {
    /// Fire and forget: a full send queue just drops the frame.
    pub fn send(&self, datagram: &[u8]) -> bool {
        if self.writer.desired_size().ok().flatten().is_none_or(|room| room <= -VOICE_BACKLOG) {
            return false;
        }
        let written = self.writer.write_with_chunk(&Uint8Array::from(datagram));
        IGNORE.with(|ignore| {
            let _ = written.catch(ignore);
        });
        true
    }
}

/// Ids for [`crate::dm`]'s connection bookkeeping, which natively uses QUIC's connection ids.
static NEXT_LINK: AtomicUsize = AtomicUsize::new(1);

pub(super) async fn serve(
    params: Params,
    shared: &Arc<Shared>,
    mut rx: mpsc::UnboundedReceiver<ClientMsg>,
    uid: fireside_identity::Uid,
    stage: &Stage,
) -> anyhow::Result<String> {
    let server = params.server;
    let emit = |event| (shared.sink)(Event::Server { server, event });

    let url = crate::invite::site_info_url(&params.address);
    // Signed in `Hello`. Taken from the address, never from the server, or a malicious server
    // could name another server's domain and relay our signature to it.
    let domain = url::Url::parse(&url)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.trim_matches(['[', ']']).trim_end_matches('.').to_owned()))
        .with_context(|| format!("{} isn't a server address", params.address))?;
    let text = fetch_text(&url).await.with_context(|| format!("couldn't reach {}", params.address))?;
    let info: Info = serde_json::from_str(&text)
        .with_context(|| format!("{} doesn't look like a Fireside server's site", params.address))?;
    if !info.domain.trim_end_matches('.').eq_ignore_ascii_case(&domain) {
        bail!("{} is the site of {}; connect to that address instead", params.address, info.domain);
    }
    let fingerprint = crate::invite::parse(&info.invite).ok().and_then(|invite| invite.fingerprint);
    if let Some(pinned) = &params.fingerprint
        && !fingerprint.as_ref().is_some_and(|seen| pinned.eq_ignore_ascii_case(seen))
    {
        bail!(
            "{} (it may have been reinstalled, or someone is intercepting the connection)",
            crate::FINGERPRINT_MISMATCH
        );
    }
    if let Some(version) = info.protocol_version.filter(|&v| v < fireside_proto::MIN_PROTOCOL_VERSION) {
        bail!("{}", super::too_old_server(Some(version)));
    }

    let transport = open(&info).await?;
    if params.fingerprint.is_none()
        && let Some(fingerprint) = fingerprint
    {
        emit(ServerEvent::FingerprintLearned(fingerprint));
    }
    session(&transport, &domain, params, shared, &mut rx, uid, stage).await
}

/// Closes the session however the connection ends, aborts included.
struct Transport(WebTransport);

impl Drop for Transport {
    fn drop(&mut self) {
        self.0.close();
    }
}

async fn fetch_text(url: &str) -> anyhow::Result<String> {
    let window = web_sys::window().context("not running in a browser window")?;
    let response = JsFuture::from(window.fetch_with_str(url)).await.map_err(js_error)?;
    let response: web_sys::Response = response.dyn_into().map_err(js_error)?;
    if !response.ok() {
        bail!("{url} answered {}", response.status());
    }
    let text = JsFuture::from(response.text().map_err(js_error)?).await.map_err(js_error)?;
    text.as_string().context("the answer wasn't text")
}

/// Opens WebTransport, checking the certificate against the published hashes.
async fn open(info: &Info) -> anyhow::Result<Transport> {
    if !Reflect::has(&js_sys::global(), &"WebTransport".into()).unwrap_or(false) {
        bail!("this browser can't connect to Fireside servers (it doesn't support WebTransport)");
    }
    let options = Object::new();
    if !info.cert_hashes.is_empty() {
        let hashes = js_sys::Array::new();
        for hash in &info.cert_hashes {
            let bytes = hex::decode(hash).context("the server's site sent a malformed certificate hash")?;
            let entry = Object::new();
            set(&entry, "algorithm", &"sha-256".into())?;
            set(&entry, "value", &Uint8Array::from(&bytes[..]))?;
            hashes.push(&entry);
        }
        set(&options, "serverCertificateHashes", &hashes)?;
    }
    let transport = Transport(WebTransport::new(&info.webtransport, &options).map_err(js_error)?);
    // Awaited so a lost connection isn't reported as an unhandled rejection.
    let closed = transport.0.closed();
    wasm_bindgen_futures::spawn_local(async move {
        let _ = JsFuture::from(closed).await;
    });
    match rt::timeout(HANDSHAKE_TIMEOUT, JsFuture::from(transport.0.ready())).await {
        Ok(Ok(_)) => Ok(transport),
        Ok(Err(e)) => Err(js_error(e).context(format!("couldn't reach {}", info.webtransport))),
        Err(_) => bail!("couldn't reach {}: timed out", info.webtransport),
    }
}

/// Signs in on a new control stream and runs the session.
async fn session(
    transport: &Transport,
    domain: &str,
    params: Params,
    shared: &Arc<Shared>,
    rx: &mut mpsc::UnboundedReceiver<ClientMsg>,
    uid: fireside_identity::Uid,
    stage: &Stage,
) -> anyhow::Result<String> {
    let server = params.server;
    let stream = JsFuture::from(transport.0.create_bidirectional_stream()).await.map_err(js_error)?;
    let stream: BidirectionalStream = stream.unchecked_into();
    let mut recv = StreamReader::new(stream.readable().get_reader().unchecked_into());
    let mut send = StreamWriter::new(stream.writable().get_writer().map_err(js_error)?);

    write_frame(&mut send, &ClientMsg::Challenge).await?;
    let challenge = rt::timeout(HANDSHAKE_TIMEOUT, read_frame::<_, ServerMsg>(&mut recv))
        .await
        .map_err(|_| anyhow!("the server didn't answer"))??;
    let ServerMsg::Challenge { nonce } = challenge else {
        bail!("unexpected answer to the challenge request: {challenge:?}");
    };
    let material = web_auth_material(&nonce, domain);
    write_frame(&mut send, &super::hello(shared, uid, &material, &params)?).await?;
    let reply = rt::timeout(HANDSHAKE_TIMEOUT, super::read_reply(&mut recv, shared, server, uid, stage))
        .await
        .map_err(|_| anyhow!("the server didn't answer"))??;
    let welcome = match reply {
        Reply::Welcomed(welcome) => *welcome,
        Reply::Ended(reason) => return Ok(reason),
    };
    let link = NEXT_LINK.fetch_add(1, Ordering::Relaxed);
    let datagrams = transport.0.datagrams();
    let voice = VoiceLink { id: link, writer: datagrams.datagrams_writable().get_writer().map_err(js_error)? };
    let version = welcome.version;
    let (links, (out, internal_rx)) = welcome.start(&mut send, shared, server, voice, uid, stage, None).await?;
    let (forwarding, internal_rx) = saved_first(shared.clone(), out.control.clone(), internal_rx);
    let internal = (out, internal_rx);
    let video = stage.if_wanted(|| shared.video.connected(server, link, internal.0.control.clone()));
    let frames: ReadableStreamDefaultReader =
        transport.0.incoming_unidirectional_streams().get_reader().unchecked_into();
    let video_rx = super::AbortOnDrop(rt::spawn(receive_video(frames, shared.clone(), server)));
    let reader: ReadableStreamDefaultReader = datagrams.datagrams_readable().get_reader().unchecked_into();
    let next = move || {
        let read = JsFuture::from(reader.read());
        async move { Some(chunk(read.await.ok()?)?.dyn_into::<Uint8Array>().ok()?.to_vec()) }
    };
    let voice_rx = super::AbortOnDrop(rt::spawn(super::receive_voice(next, shared.clone(), server)));
    match super::run(&mut send, recv, shared, server, version, uid, rx, internal).await? {
        End::Closed => {
            drop((voice_rx, video_rx, forwarding, links, video));
            // As natively: what's still on its way would be lost, so the server hangs up first.
            let _ = rt::timeout(super::LAST_WORDS, async {
                let _ = send.shutdown().await;
                let _ = JsFuture::from(transport.0.closed()).await;
            })
            .await;
            Ok("disconnected".to_owned())
        }
        End::Lost(reason) => Ok(reason),
    }
}

/// Answers the fetches among the core's own messages, `from`, with what this browser saved on an earlier
/// visit. The rest go on to the server, through what this returns, until the task with it is dropped.
/// `connection` is where those messages were sent: the one the pictures are awaited from.
fn saved_first(
    shared: Arc<Shared>,
    connection: mpsc::UnboundedSender<ClientMsg>,
    mut from: mpsc::UnboundedReceiver<ClientMsg>,
) -> (super::AbortOnDrop, mpsc::UnboundedReceiver<ClientMsg>) {
    let (on, rest) = mpsc::unbounded_channel();
    let forwarding = rt::spawn(async move {
        while let Some(msg) = from.recv().await {
            let (shared, connection, server) = (shared.clone(), connection.clone(), on.clone());
            match msg {
                // Each on its own, so nothing waits for the storage but the picture itself.
                ClientMsg::FetchImage { hash } => drop(rt::spawn(async move {
                    match shared.images.saved(&hash).await {
                        Some(bytes) => shared.images.received(hash, &bytes, &connection),
                        None => drop(server.send(msg)),
                    }
                })),
                ClientMsg::FetchSound { hash } => drop(rt::spawn(async move {
                    match shared.audio.saved_sound(&hash).await {
                        Some(bytes) => shared.audio.sound_received(hash, Some(&bytes)),
                        None => drop(server.send(msg)),
                    }
                })),
                msg => drop(on.send(msg)),
            }
        }
    });
    (super::AbortOnDrop(forwarding), rest)
}

/// What a stream's reader read, or `None` at its end.
fn chunk(read: JsValue) -> Option<JsValue> {
    let done = Reflect::get(&read, &"done".into()).ok().and_then(|d| d.as_bool()).unwrap_or(false);
    if done { None } else { Reflect::get(&read, &"value".into()).ok() }
}

/// Reads the frames of the streams you watch: each comes on a stream of its own.
async fn receive_video(streams: ReadableStreamDefaultReader, shared: Arc<Shared>, server: crate::ServerId) {
    while let Some(stream) = JsFuture::from(streams.read()).await.ok().and_then(chunk) {
        let stream: web_sys::ReadableStream = stream.unchecked_into();
        let shared = shared.clone();
        rt::spawn(async move {
            let mut recv = StreamReader::new(stream.get_reader().unchecked_into());
            match rt::timeout(crate::watch::FRAME_TIMEOUT, read_relayed(&mut recv)).await {
                Ok(Ok((sender, frame))) => shared.video.frame(server, sender, frame),
                refused => {
                    if let Ok(Err(e)) = refused {
                        tracing::debug!("dropped a video stream: {e}");
                    }
                    let _ = JsFuture::from(recv.reader.cancel()).await;
                }
            }
        });
    }
}

fn set(target: &Object, key: &str, value: &JsValue) -> anyhow::Result<()> {
    Reflect::set(target, &key.into(), value).map_err(js_error)?;
    Ok(())
}

/// A JavaScript exception as an error: its message if it has one.
fn js_error(e: JsValue) -> anyhow::Error {
    let message = Reflect::get(&e, &"message".into()).ok().and_then(|m| m.as_string());
    anyhow!(message.or_else(|| e.as_string()).unwrap_or_else(|| format!("{e:?}")))
}

fn io_error(e: JsValue) -> io::Error {
    io::Error::other(js_error(e).to_string())
}

/// A WebTransport stream's readable side as [`AsyncRead`].
struct StreamReader {
    reader: ReadableStreamDefaultReader,
    pending: Option<JsFuture>,
    chunk: Vec<u8>,
    pos: usize,
    done: bool,
}

impl StreamReader {
    fn new(reader: ReadableStreamDefaultReader) -> Self {
        Self { reader, pending: None, chunk: Vec::new(), pos: 0, done: false }
    }
}

impl AsyncRead for StreamReader {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.pos < this.chunk.len() {
                let n = buf.remaining().min(this.chunk.len() - this.pos);
                buf.put_slice(&this.chunk[this.pos..this.pos + n]);
                this.pos += n;
                return Poll::Ready(Ok(()));
            }
            if this.done {
                return Poll::Ready(Ok(()));
            }
            let reader = &this.reader;
            let pending = this.pending.get_or_insert_with(|| JsFuture::from(reader.read()));
            let result = ready!(pending.poll_unpin(cx));
            this.pending = None;
            let result = result.map_err(io_error)?;
            if Reflect::get(&result, &"done".into()).ok().and_then(|d| d.as_bool()).unwrap_or(false) {
                this.done = true;
                continue;
            }
            let value = Reflect::get(&result, &"value".into()).map_err(io_error)?;
            this.chunk = Uint8Array::new(&value).to_vec();
            this.pos = 0;
        }
    }
}

/// A WebTransport stream's writable side as [`AsyncWrite`]. Each write is handed to the stream
/// at once; the next write (or a flush) waits for it to be accepted.
struct StreamWriter {
    writer: WritableStreamDefaultWriter,
    pending: Option<JsFuture>,
}

impl StreamWriter {
    fn new(writer: WritableStreamDefaultWriter) -> Self {
        Self { writer, pending: None }
    }

    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(pending) = &mut self.pending {
            let result = ready!(pending.poll_unpin(cx));
            self.pending = None;
            result.map_err(io_error)?;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for StreamWriter {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_pending(cx))?;
        let chunk = Uint8Array::from(buf);
        this.pending = Some(JsFuture::from(this.writer.write_with_chunk(&chunk)));
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_pending(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_pending(cx))?;
        // Ends the stream; closing the transport ends it anyway, so its outcome doesn't matter.
        IGNORE.with(|ignore| {
            let _ = this.writer.close().catch(ignore);
        });
        Poll::Ready(Ok(()))
    }
}
