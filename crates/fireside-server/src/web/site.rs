//! The site on TCP, in plain HTTP behind an HTTPS proxy: the browser client's files and a little
//! JSON about the server.
//!
//! - `/api/info`: name, MOTD, how many are online, the invite link, and where and how browsers
//!   connect: the WebTransport URL and the hashes of the certificates it presents.
//! - `/icon`: the server icon.
//! - `/api/webhooks/…`: where programs post messages (see [`crate::integrations::webhook`]).
//! - `/auth/…`: signing in with the server's provider, if it has one (see [`crate::sign_in`]).
//! - anything else: a file from `web.site_dir` (paths without one fall back to `index.html`), or
//!   a built-in status page when there's no client build. See [`static_file`] for how browsers
//!   keep them.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use bytes::Bytes;
use http::header::{
    ACCEPT_ENCODING, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, ETAG, HeaderValue,
    IF_NONE_MATCH, VARY,
};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::Full;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};

use super::certs::WebCerts;
use crate::Ctx;
use crate::integrations::webhook;
use crate::sign_in::pages as sign_in;

/// How long a request's headers may take. HTTP/1 counts the wait for the next request on an open
/// connection as part of that, so it's also how long those stay open when idle: longer than the
/// usual minute that proxies keep theirs, so that they're the ones to close them.
const HEADERS_TIMEOUT: Duration = Duration::from_secs(75);

struct Site {
    ctx: Arc<Ctx>,
    certs: WebCerts,
    invite: String,
    dir: Option<PathBuf>,
    hashes: Hashes,
}

/// Binds the site's port and serves it in the background. Fails if the port can't be bound.
pub fn spawn(certs: &WebCerts, ctx: Arc<Ctx>, invite: String) -> anyhow::Result<()> {
    let web = ctx.config().web.clone();
    let listener = std::net::TcpListener::bind(web.http_bind)
        .with_context(|| format!("binding tcp/{} for the web site", web.http_bind))?;
    listener.set_nonblocking(true)?;
    let listener = TcpListener::from_std(listener)?;

    // The same folder a server update puts a new build in (see `crate::update`).
    let dir = ctx.site_dir();
    let what = match &dir {
        Some(dir) => format!("the browser client from {}", dir.display()),
        None => "a status page (set web.site_dir to serve the browser client)".to_owned(),
    };
    tracing::info!("serving {what} on http://{} for https://{}/", web.http_bind, web.domain);
    tracing::info!("browsers connect over WebTransport to {}", ctx.config().webtransport_url());
    let site = Arc::new(Site { ctx, certs: certs.clone(), invite, dir, hashes: Hashes::default() });

    tokio::spawn(async move {
        loop {
            let tcp = match listener.accept().await {
                Ok((tcp, _)) => tcp,
                Err(e) => {
                    tracing::warn!("web site accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let site = site.clone();
            tokio::spawn(serve(tcp, HEADERS_TIMEOUT, move |req| respond(req, site.clone())));
        }
    });
    Ok(())
}

/// Answers requests on one connection until it ends, or one takes over `limit` to send its headers.
/// Bodies, both ways, may take as long as they need.
async fn serve<F>(tcp: TcpStream, limit: Duration, answer: impl Fn(Request<Incoming>) -> F)
where
    F: Future<Output = Result<Reply, Infallible>> + Send + 'static,
{
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    // This also covers working out which version it is. The buffer is small because hyper starts on
    // the next request's headers once the end of an answer is in it, however slowly that then goes out.
    builder.http1().timer(TokioTimer::new()).header_read_timeout(limit).max_buf_size(4 * PIECE);
    // HTTP/2 has no such limit, but whoever is partway through headers can't answer a ping.
    builder.http2().timer(TokioTimer::new()).keep_alive_interval(limit).keep_alive_timeout(limit);
    let service = service_fn(|req| {
        let answered = answer(req);
        async { answered.await.map(|reply| reply.map(Pieces)) }
    });
    let served = builder.serve_connection(TokioIo::new(tcp), service).await;
    if let Err(e) = served {
        tracing::debug!("web connection ended: {e}");
    }
}

/// How much of an answer hyper is given at once.
const PIECE: usize = 16 * 1024;

/// A body in [`PIECE`]s, for [`serve`]: hyper takes a whole one into its buffer at once, whatever
/// its size.
struct Pieces(Full<Bytes>);

impl hyper::body::Body for Pieces {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let Some(Ok(frame)) = std::task::ready!(Pin::new(&mut self.0).poll_frame(cx)) else { return Poll::Ready(None) };
        let mut piece = frame.into_data().unwrap_or_default();
        if piece.len() > PIECE {
            self.0 = Full::new(piece.split_off(PIECE));
        }
        Poll::Ready(Some(Ok(Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}

type Reply = Response<Full<Bytes>>;

async fn respond(req: Request<Incoming>, site: Arc<Site>) -> Result<Reply, Infallible> {
    if req.uri().path().starts_with(webhook::PATH) {
        return Ok(with_common_headers(webhook::receive(&site.ctx, req).await));
    }
    if let Some(offered) = site.ctx.sign_in.as_ref().filter(|_| req.uri().path().starts_with(sign_in::PATH)) {
        return Ok(with_common_headers(sign_in::respond(offered, req).await));
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return Ok(plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"));
    }
    let path = req.uri().path();
    let reply = match path {
        "/api/info" => info(&site),
        "/icon" => icon(&site).await,
        _ => match &site.dir {
            Some(_) => {
                let (uri, headers) = (req.uri().clone(), req.headers().clone());
                let site = site.clone();
                // Reading and hashing the app's 28 MB would hold up everything else on this thread.
                tokio::task::spawn_blocking(move || {
                    let dir = site.dir.as_deref()?;
                    Some(static_file(dir, &site.hashes, &uri, &headers))
                })
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| plain(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read that"))
            }
            None if path == "/" => page(&site),
            None => plain(StatusCode::NOT_FOUND, "not found"),
        },
    };
    Ok(with_common_headers(reply))
}

fn info(site: &Site) -> Reply {
    let config = site.ctx.config();
    let body = serde_json::json!({
        "name": config.name,
        "motd": config.motd,
        "online": site.ctx.hub.online(),
        "max_clients": config.max_clients,
        "min_security_level": config.min_security_level,
        "has_icon": config.icon.is_some(),
        "invite": site.invite,
        // What a browser signs in for (see fireside_proto::web_auth_material).
        "domain": config.web.domain.trim(),
        "webtransport": config.webtransport_url(),
        "cert_hashes": site.certs.hashes(),
        "protocol_version": fireside_proto::PROTOCOL_VERSION,
    });
    let mut reply = Response::new(Full::new(Bytes::from(body.to_string())));
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    reply.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    // Public anyway, and a browser client served from another server's site needs it to connect.
    reply.headers_mut().insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    reply
}

async fn icon(site: &Site) -> Reply {
    let hash = site.ctx.config().icon_hash();
    let bytes = match hash {
        Some(hash) => site.ctx.db.image(&hash).await.ok().flatten(),
        None => None,
    };
    let Some(bytes) = bytes else {
        return plain(StatusCode::NOT_FOUND, "no icon");
    };
    let mime = match fireside_proto::image::sniff(&bytes) {
        Some(fireside_proto::ImageFormat::Png) => "image/png",
        Some(fireside_proto::ImageFormat::Jpeg) => "image/jpeg",
        Some(fireside_proto::ImageFormat::Webp) => "image/webp",
        Some(fireside_proto::ImageFormat::Gif) => "image/gif",
        None => return plain(StatusCode::NOT_FOUND, "no icon"),
    };
    let mut reply = Response::new(Full::new(Bytes::from(bytes)));
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(mime));
    reply.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    reply
}

/// How much of a SHA-256, in hex digits, a URL or a file name has to give to stand for a file's
/// contents. Rune's build puts 16 in the page's URLs and 12 in file names.
const MIN_HASH: usize = 12;
/// How much of one names a compressed copy (see `tools/compress-web.py`).
const COPY_HASH: usize = 16;

/// The SHA-256, in hex, of files as they were when last read, so that checking whether a browser's
/// copy is current doesn't take reading the file.
#[derive(Default)]
struct Hashes(Mutex<HashMap<PathBuf, (SystemTime, u64, String)>>);

impl Hashes {
    fn get(&self, path: &Path, meta: &Metadata) -> Option<String> {
        let hashes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (modified, len, hash) = hashes.get(path)?;
        (*len == meta.len() && meta.modified().is_ok_and(|m| m == *modified)).then(|| hash.clone())
    }

    fn put(&self, path: &Path, meta: &Metadata, hash: &str) {
        let Ok(modified) = meta.modified() else { return };
        let mut hashes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        hashes.insert(path.to_owned(), (modified, meta.len(), hash.to_owned()));
    }
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The file in `dir` that `uri` asks for.
///
/// Browsers may keep it for good if the URL has the hash of its contents, as those in a build's
/// page do, and otherwise have to ask each time whether it changed. The hash is checked against
/// what's sent: during an update, or from a tab that's still on the old build, a URL can ask for a
/// build that's no longer there. It then gets the current file, but not to keep.
///
/// A build comes with compressed copies of its files, which go to whoever takes Brotli. A copy's
/// name has the hashes of the file it's of and of itself, so one that isn't of the current file, or
/// isn't all there yet, is passed over.
fn static_file(dir: &Path, hashes: &Hashes, uri: &Uri, headers: &HeaderMap) -> Reply {
    let Some(rel) = safe_relative(uri.path()) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    let mut path = dir.join(&rel);
    if path.is_dir() {
        path = path.join("index.html");
    }
    let file = match File::open(&path) {
        // Client-side routes (no file extension) get the app; missing assets get a 404.
        Err(_) if !rel.rsplit('/').next().unwrap_or_default().contains('.') => {
            path = dir.join("index.html");
            File::open(&path)
        }
        file => file,
    };
    file.and_then(|file| answer_with(&path, file, hashes, uri, headers))
        .unwrap_or_else(|_| plain(StatusCode::NOT_FOUND, "not found"))
}

/// [`static_file`], once it has found and opened the file.
fn answer_with(path: &Path, mut file: File, hashes: &Hashes, uri: &Uri, headers: &HeaderMap) -> std::io::Result<Reply> {
    // Of the open file: by now, an update may have put another at `path`.
    let meta = file.metadata()?;
    let mut read = || {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let hash = hash(&bytes);
        hashes.put(path, &meta, &hash);
        std::io::Result::Ok((hash, bytes))
    };
    let (mut current, mut bytes) = match hashes.get(path, &meta) {
        Some(hash) => (hash, None),
        None => read().map(|(hash, bytes)| (hash, Some(bytes)))?,
    };

    let mut reply = Response::new(Full::default());
    if has_current(headers, &current) {
        *reply.status_mut() = StatusCode::NOT_MODIFIED;
    } else {
        let copy = if takes_brotli(headers) { brotli_copy(path, &current) } else { None };
        let body = if let Some(copy) = copy {
            reply.headers_mut().insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
            copy
        } else if let Some(bytes) = bytes.take() {
            bytes
        } else {
            // Hashed again, so that the hash it goes out under is surely its own.
            let (hash, bytes) = read()?;
            current = hash;
            bytes
        };
        *reply.body_mut() = Full::new(body.into());
        reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(mime_type(path)));
    }
    let keep = !mime_type(path).starts_with("text/html") && names_contents(path, uri, &current);
    let cache = if keep { "public, max-age=31536000, immutable" } else { "no-cache" };
    reply.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    reply.headers_mut().insert(VARY, HeaderValue::from_static("accept-encoding"));
    if let Ok(tag) = HeaderValue::from_str(&etag(&current)) {
        reply.headers_mut().insert(ETAG, tag);
    }
    Ok(reply)
}

/// A weak one, since it's the same however the file is compressed on the way.
fn etag(hash: &str) -> String {
    format!("W/\"{}\"", &hash[..32])
}

/// Whether the browser already has the file with this hash.
fn has_current(headers: &HeaderMap, hash: &str) -> bool {
    let etag = etag(hash);
    let ours = etag.trim_start_matches("W/");
    let mut tags = headers.get_all(IF_NONE_MATCH).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    tags.any(|tag| matches!(tag.trim(), "*") || tag.trim().trim_start_matches("W/") == ours)
}

/// Whether the URL or the file's name has this hash, so that it can only ever mean these contents.
fn names_contents(path: &Path, uri: &Uri, hash: &str) -> bool {
    let is_ours = |part: &str| part.len() >= MIN_HASH && hash.starts_with(part);
    let mut query = uri.query().unwrap_or_default().split('&');
    match query.find_map(|pair| pair.strip_prefix("v=")) {
        Some(version) => is_ours(version),
        None => path.file_name().and_then(|n| n.to_str()).is_some_and(|name| name.split('.').any(is_ours)),
    }
}

/// Whether the request's `Accept-Encoding` allows Brotli.
fn takes_brotli(headers: &HeaderMap) -> bool {
    let mut accepted =
        headers.get_all(ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    accepted.any(|coding| {
        let mut parts = coding.split(';').map(str::trim);
        let named = parts.next().is_some_and(|name| name.eq_ignore_ascii_case("br"));
        let refused = parts.any(|p| {
            let weight = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q="));
            weight.is_some_and(|q| q.trim().parse::<f32>().map_or(true, |q| q <= 0.0))
        });
        named && !refused
    })
}

/// The compressed copy of the file at `path` whose contents have `hash`, if there is one:
/// `<file>.<its hash>.<the copy's hash>.br`.
fn brotli_copy(path: &Path, hash_of_file: &str) -> Option<Vec<u8>> {
    let start = format!("{}.{}.", path.file_name()?.to_str()?, &hash_of_file[..COPY_HASH]);
    std::fs::read_dir(path.parent()?).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name();
        let of_copy = name.to_str()?.strip_prefix(&start)?.strip_suffix(".br")?;
        let copy = std::fs::read(entry.path()).ok()?;
        (of_copy.len() == COPY_HASH && hash(&copy).starts_with(of_copy)).then_some(copy)
    })
}

/// A URL path as a path relative to the site folder, or `None` if it tries to leave it.
fn safe_relative(path: &str) -> Option<String> {
    let rel = path.trim_start_matches('/');
    if rel.is_empty() {
        return Some("index.html".into());
    }
    let ok = rel.split('/').all(|seg| {
        !seg.is_empty() && seg != "." && seg != ".." && !seg.contains(['\\', ':', '%']) && !seg.starts_with('.')
    });
    ok.then(|| rel.to_owned())
}

fn mime_type(file: &Path) -> &'static str {
    match file.extension().and_then(|e| e.to_str()).unwrap_or_default() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn plain(status: StatusCode, text: &'static str) -> Reply {
    let mut reply = Response::new(Full::new(Bytes::from_static(text.as_bytes())));
    *reply.status_mut() = status;
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    reply
}

fn with_common_headers(mut reply: Reply) -> Reply {
    let headers = reply.headers_mut();
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("strict-transport-security", HeaderValue::from_static("max-age=31536000"));
    reply
}

/// The built-in page for servers without a client build: name, MOTD, who's around, invite.
fn page(site: &Site) -> Reply {
    let config = site.ctx.config();
    let online = site.ctx.hub.online();
    let icon = if config.icon.is_some() { r#"<img class="icon" src="/icon" alt="">"# } else { "" };
    let people = match online {
        0 => "Nobody's here right now".to_owned(),
        1 => "1 person here now".to_owned(),
        n => format!("{n} people here now"),
    };
    let html = format!(
        include_str!("status.html"),
        name = escape(&config.name),
        motd = escape(&config.motd),
        icon = icon,
        people = people,
        invite = escape(&site.invite),
    );
    let mut reply = Response::new(Full::new(Bytes::from(html)));
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    reply.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    reply
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{Instant, sleep, timeout};

    use super::*;
    use crate::web::install::TempDir;

    const LIMIT: Duration = Duration::from_millis(600);

    /// A connection that's served with [`LIMIT`], and answered with `len` bytes.
    async fn connection(len: usize) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        tokio::spawn(serve(tcp, LIMIT, move |_| async move { Ok(Response::new(Full::new(vec![b'x'; len].into()))) }));
        client
    }

    fn frame(kind: u8, flags: u8, stream: u8, payload: &[u8]) -> Vec<u8> {
        [&[0, 0, payload.len() as u8, kind, flags, 0, 0, 0, stream], payload].concat()
    }

    #[tokio::test]
    async fn a_connection_that_never_finishes_its_headers_is_closed() {
        const ASK: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n";
        let preface = [b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".as_slice(), &frame(4, 0, 0, &[])].concat();
        // GET http://…/, whole and then without its end.
        let (whole, part) = (frame(1, 5, 1, &[0x82, 0x84, 0x86]), frame(1, 1, 3, &[0x82]));
        let cases = [
            ("nothing", vec![]),
            ("half a request", ASK.to_vec()),
            ("half a second request", [ASK, b"\r\n", ASK].concat()),
            ("half a word", b"PRI * HT".to_vec()),
            ("no HTTP/2 request", preface.clone()),
            ("half an HTTP/2 request", [preface.as_slice(), &part].concat()),
            ("half a second HTTP/2 request", [preface.as_slice(), &whole, &part].concat()),
        ];
        let checks = cases.map(|(what, sent)| async move {
            let mut client = connection(1).await;
            let began = Instant::now();
            client.write_all(&sent).await.unwrap();
            let mut heard = Vec::new();
            let ended = timeout(LIMIT * 15, client.read_to_end(&mut heard)).await;
            assert!(ended.is_ok(), "{what}: still open");
            assert!(began.elapsed() >= LIMIT, "{what}: closed after {:?}", began.elapsed());
        });
        all_of(checks).await;
    }

    async fn all_of<F: Future<Output = ()> + Send + 'static>(all: impl IntoIterator<Item = F>) {
        let all: Vec<_> = all.into_iter().map(tokio::spawn).collect();
        for one in all {
            one.await.unwrap();
        }
    }

    /// Bigger than what fits in the buffers between them, so the server has to wait for the reader.
    const DOWNLOAD: usize = 32 << 20;

    #[tokio::test]
    async fn slow_downloads_and_short_waits_are_left_alone() {
        let http1 = async {
            let mut client = connection(DOWNLOAD).await;
            for round in 0..2 {
                client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
                sleep(LIMIT * 3).await;
                let mut left = DOWNLOAD;
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(client.read_u8().await.unwrap_or_else(|e| panic!("request {round}: {e}")));
                }
                let mut chunk = vec![0; 1 << 20];
                while left > 0 {
                    let n = client.read(&mut chunk[..left.min(1 << 20)]).await.unwrap();
                    assert!(n > 0, "cut off with {left} bytes left");
                    left -= n;
                }
                sleep(LIMIT / 6).await;
            }
        };
        let http2 = async {
            let io = TokioIo::new(connection(DOWNLOAD).await);
            let (mut ask, driving) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io).await.unwrap();
            tokio::spawn(driving);
            for _ in 0..2 {
                let req = Request::get("http://localhost/").body(Full::<Bytes>::default()).unwrap();
                let mut body = ask.send_request(req).await.unwrap().into_body();
                sleep(LIMIT * 3).await;
                let mut got = 0;
                while let Some(frame) = body.frame().await {
                    got += frame.unwrap().into_data().map_or(0, |d| d.len());
                }
                assert_eq!(got, DOWNLOAD);
            }
        };
        tokio::join!(http1, http2);
    }

    #[test]
    fn paths_cannot_leave_the_site_folder() {
        assert_eq!(safe_relative("/").as_deref(), Some("index.html"));
        assert_eq!(safe_relative("/app_bg.wasm").as_deref(), Some("app_bg.wasm"));
        assert_eq!(safe_relative("/snippets/rune-abc/x.js").as_deref(), Some("snippets/rune-abc/x.js"));
        for bad in ["/../x", "/a/../../x", "/a//b", "/C:/x", "/a\\..\\x", "/%2e%2e/x", "/.env", "/./x"] {
            assert_eq!(safe_relative(bad), None, "{bad}");
        }
    }

    /// Asks for `url` from the files in `dir`, with these request headers.
    fn get(dir: &TempDir, hashes: &Hashes, url: &str, headers: &[(http::HeaderName, &str)]) -> Response<Vec<u8>> {
        let headers = headers.iter().map(|(name, value)| (name.clone(), value.parse().unwrap())).collect();
        let (head, body) = static_file(&dir.0, hashes, &url.parse().unwrap(), &headers).into_parts();
        let body = futures_util::FutureExt::now_or_never(body.collect()).unwrap().unwrap().to_bytes();
        Response::from_parts(head, body.into())
    }

    fn header(reply: &Response<Vec<u8>>, name: http::HeaderName) -> Option<&str> {
        reply.headers().get(name).map(|v| v.to_str().unwrap())
    }

    /// Writes `packed` as a compressed copy of a file `rel` that holds `raw`.
    fn write_copy(dir: &TempDir, rel: &str, raw: &[u8], packed: &[u8]) {
        dir.write(&format!("{rel}.{}.{}.br", &hash(raw)[..16], &hash(packed)[..16]), packed);
    }

    const FOR_GOOD: Option<&str> = Some("public, max-age=31536000, immutable");
    const ASK_FIRST: Option<&str> = Some("no-cache");

    #[test]
    fn only_urls_with_the_hash_of_what_they_get_are_kept_for_good() {
        let (dir, hashes) = (TempDir::new(), Hashes::default());
        let (old, new) = (hash(b"old build"), hash(b"new build"));
        let spell = format!("/spell.{}.wasm", &hash(b"spell")[..12]);
        dir.write("app.js", b"old build");
        dir.write("index.html", b"page");
        dir.write(&spell[1..], b"spell");
        let cache = |url: &str| {
            // The second time, the hash is one it remembers.
            let [first, second] = [(); 2].map(|()| get(&dir, &hashes, url, &[]));
            assert_eq!(first.body(), second.body(), "{url}");
            assert_eq!(header(&first, CACHE_CONTROL), header(&second, CACHE_CONTROL), "{url}");
            (header(&first, CACHE_CONTROL).map(str::to_owned), first.into_body())
        };
        let (kept, asks) = (FOR_GOOD.map(str::to_owned), ASK_FIRST.map(str::to_owned));

        assert_eq!(cache(&format!("/app.js?v={}", &old[..16])), (kept.clone(), b"old build".to_vec()));
        assert_eq!(cache(&spell), (kept.clone(), b"spell".to_vec()));
        for url in ["/app.js", "/app.js?v=", "/app.js?v=1", &format!("/app.js?v={}", &old[..8])] {
            assert_eq!(cache(url), (asks.clone(), b"old build".to_vec()), "{url}");
        }
        // Pages never are, by whatever URL.
        for url in ["/".to_owned(), "/some/route".to_owned(), format!("/index.html?v={}", &hash(b"page")[..16])] {
            assert_eq!(cache(&url), (asks.clone(), b"page".to_vec()), "{url}");
        }

        // The new page can ask before its files are there, and an old one after they've gone.
        assert_eq!(cache(&format!("/app.js?v={}", &new[..16])), (asks.clone(), b"old build".to_vec()));
        dir.write("app.js", b"new build, longer");
        assert_eq!(cache(&format!("/app.js?v={}", &old[..16])), (asks, b"new build, longer".to_vec()));
        let now = hash(b"new build, longer");
        assert_eq!(cache(&format!("/app.js?v={}", &now[..16])), (kept, b"new build, longer".to_vec()));
    }

    #[test]
    fn a_remembered_hash_that_went_stale_does_no_harm() {
        let (dir, hashes) = (TempDir::new(), Hashes::default());
        dir.write("app.js", b"new");
        // As if the file had been replaced by one of the same size and time.
        let path = dir.0.join("app.js");
        hashes.put(&path, &std::fs::metadata(&path).unwrap(), &hash(b"old"));
        let reply = get(&dir, &hashes, &format!("/app.js?v={}", &hash(b"old")[..16]), &[]);
        assert_eq!((header(&reply, CACHE_CONTROL), reply.body().as_slice()), (ASK_FIRST, b"new".as_slice()));
        assert_eq!(header(&reply, ETAG), Some(etag(&hash(b"new")).as_str()));
    }

    #[test]
    fn files_a_browser_already_has_are_not_sent_again() {
        let (dir, hashes) = (TempDir::new(), Hashes::default());
        dir.write("font.ttf", b"font");
        let first = get(&dir, &hashes, "/font.ttf", &[]);
        assert_eq!((first.status(), first.body().as_slice()), (StatusCode::OK, b"font".as_slice()));
        let tag = header(&first, ETAG).unwrap();

        for tags in [tag, tag.trim_start_matches("W/"), &format!("\"other\", {tag}"), "*"] {
            let again = get(&dir, &hashes, "/font.ttf", &[(IF_NONE_MATCH, tags)]);
            assert_eq!((again.status(), again.body().len()), (StatusCode::NOT_MODIFIED, 0), "{tags}");
            assert_eq!(header(&again, ETAG), Some(tag));
            assert_eq!(header(&again, CACHE_CONTROL), ASK_FIRST);
            assert_eq!(header(&again, VARY), Some("accept-encoding"));
        }
        dir.write("font.ttf", b"another font");
        let changed = get(&dir, &hashes, "/font.ttf", &[(IF_NONE_MATCH, tag)]);
        assert_eq!((changed.status(), changed.body().as_slice()), (StatusCode::OK, b"another font".as_slice()));
    }

    #[test]
    fn compressed_copies_go_to_browsers_that_take_them() {
        let (dir, hashes) = (TempDir::new(), Hashes::default());
        dir.write("app_bg.wasm", b"the app");
        write_copy(&dir, "app_bg.wasm", b"the app", b"packed");
        let url = format!("/app_bg.wasm?v={}", &hash(b"the app")[..16]);

        for (accepts, packed) in [
            ("gzip, deflate, br, zstd", true),
            ("BR;q=0.5", true),
            ("gzip", false),
            ("br;q=0, gzip", false),
            ("br; q=0.000", false),
            ("", false),
        ] {
            let reply = get(&dir, &hashes, &url, &[(ACCEPT_ENCODING, accepts)]);
            let body: &[u8] = if packed { b"packed" } else { b"the app" };
            assert_eq!(reply.body(), body, "{accepts}");
            assert_eq!(header(&reply, CONTENT_ENCODING), packed.then_some("br"), "{accepts}");
            assert_eq!(header(&reply, CONTENT_TYPE), Some("application/wasm"));
            assert_eq!(header(&reply, VARY), Some("accept-encoding"));
            assert_eq!(header(&reply, CACHE_CONTROL), FOR_GOOD);
        }
    }

    #[test]
    fn copies_of_another_build_or_half_written_are_passed_over() {
        let (dir, hashes) = (TempDir::new(), Hashes::default());
        dir.write("app.js", b"new");
        write_copy(&dir, "app.js", b"old", b"packed old");
        let ask = || get(&dir, &hashes, "/app.js", &[(ACCEPT_ENCODING, "br")]);
        assert_eq!((ask().body().as_slice(), header(&ask(), CONTENT_ENCODING)), (b"new".as_slice(), None));

        let copy = format!("app.js.{}.{}.br", &hash(b"new")[..16], &hash(b"packed new")[..16]);
        dir.write(&copy, b"packed");
        assert_eq!((ask().body().as_slice(), header(&ask(), CONTENT_ENCODING)), (b"new".as_slice(), None));
        dir.write(&copy, b"packed new");
        assert_eq!((ask().body().as_slice(), header(&ask(), CONTENT_ENCODING)), (b"packed new".as_slice(), Some("br")));
    }

    #[test]
    fn escapes_html() {
        assert_eq!(escape(r#"<b>"Tom" & 'Jerry'</b>"#), "&lt;b&gt;&quot;Tom&quot; &amp; &#39;Jerry&#39;&lt;/b&gt;");
    }
}
