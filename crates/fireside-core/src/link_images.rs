//! Images linked from chat messages: finding them in message text and fetching them.
//!
//! Fetching a link tells whoever hosts it your IP address, so the UI only asks for an image when
//! the user allows it (the "Show images from links" setting, or a click on one placeholder). The
//! fetch itself is strict:
//!
//! - `http`/`https` only, no credentials in the URL, and no loopback, private or link-local
//!   addresses (a link must not make your client poke at your router). Hosts are resolved and
//!   checked before connecting, on every redirect hop. A host that resolves differently between
//!   the check and the connection (DNS rebinding) isn't caught; the size and type checks below
//!   still apply to whatever answers.
//! - at most [`MAX_REDIRECTS`] redirects, each one checked like the first URL
//! - [`TIMEOUT`] for the whole fetch (lookups, redirects and body), and at most [`MAX_BYTES`]
//! - the bytes must really be a PNG, JPEG, WebP or GIF (by magic bytes, whatever the server says)
//! - no cookies, no referrer, and a generic User-Agent without version or platform
//!
//! Fetched bytes are kept in memory (bounded by [`CACHE_BYTES`]) for the rest of the run. Nothing
//! is written to disk, so the app's data directory doesn't become a record of what you've seen.

#[cfg(not(web))]
use std::collections::{HashMap, VecDeque};
#[cfg(not(web))]
use std::io::Read;
#[cfg(not(web))]
use std::net::ToSocketAddrs;
use std::net::{IpAddr, Ipv4Addr};
#[cfg(not(web))]
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(not(web))]
use std::time::Instant;

#[cfg(not(web))]
use fireside_proto::image;
#[cfg(not(web))]
use tokio::sync::Semaphore;
use url::Url;

use crate::{Event, Sink};

/// Largest image a link may point to.
pub const MAX_BYTES: u64 = 8 * 1024 * 1024;
/// The whole fetch, redirects included.
pub const TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_REDIRECTS: u32 = 3;
/// Most embeds shown under one message.
pub const MAX_PER_MESSAGE: usize = 4;
/// Memory kept for fetched images.
pub const CACHE_BYTES: usize = 64 * 1024 * 1024;
#[cfg(not(web))]
/// Fetches running at once.
const CONCURRENT: usize = 4;
#[cfg(not(web))]
/// Says what's asking without saying who: no version, platform or anything per-install.
const USER_AGENT: &str = "Mozilla/5.0 (compatible; link preview)";
/// Longest URL worth looking at.
const MAX_URL_LEN: usize = 2048;

/// An image link found in a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLink {
    /// The URL as written (after trimming surrounding punctuation).
    pub url: String,
    /// Host name for display ("i.example.com").
    pub host: String,
}

/// Finds links to PNG, JPEG, GIF and WebP images in `text`, by extension, in order and without
/// duplicates, at most [`MAX_PER_MESSAGE`]. Works on plain text and on Markdown
/// (`![alt](url)`, `<url>`).
pub fn image_links(text: &str) -> Vec<ImageLink> {
    let mut out: Vec<ImageLink> = Vec::new();
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while out.len() < MAX_PER_MESSAGE {
        let Some(start) = next_link_start(&lower, from) else { break };
        let rest = &text[start..];
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`')).unwrap_or(rest.len());
        from = start + end.max(1);
        let candidate = trim_link(&rest[..end]);
        if let Some(link) = image_link(candidate)
            && !out.iter().any(|l| l.url == link.url)
        {
            out.push(link);
        }
    }
    out
}

/// Byte offset of the next `http://` or `https://` at or after `from`, in lowercased text.
fn next_link_start(lower: &str, from: usize) -> Option<usize> {
    let rest = lower.get(from..)?;
    let http = rest.find("http://");
    let https = rest.find("https://");
    let at = match (http, https) {
        (Some(a), Some(b)) => a.min(b),
        (a, b) => a.or(b)?,
    };
    Some(from + at)
}

/// Strips punctuation that ends a sentence or wraps a link, keeping `)` that closes a `(` inside
/// the URL (Wikipedia-style links).
fn trim_link(mut s: &str) -> &str {
    loop {
        let Some(last) = s.chars().last() else { return s };
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '_' | ']' | '}' => true,
            ')' => s.matches(')').count() > s.matches('(').count(),
            _ => false,
        };
        if !strip {
            return s;
        }
        s = &s[..s.len() - last.len_utf8()];
    }
}

/// `candidate` as an image link, if it's an http(s) URL whose path ends in an image extension.
fn image_link(candidate: &str) -> Option<ImageLink> {
    if candidate.len() > MAX_URL_LEN {
        return None;
    }
    let url = Url::parse(candidate).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_owned();
    let path = url.path().to_ascii_lowercase();
    let ext = path.rsplit_once('.')?.1;
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp").then(|| ImageLink { url: candidate.to_owned(), host })
}

/// What a fetch may do. [`Limits::default`] is what the app uses; tests loosen `allow_private` to
/// talk to a local server.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: u64,
    pub max_redirects: u32,
    pub timeout: Duration,
    pub allow_private: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_bytes: MAX_BYTES, max_redirects: MAX_REDIRECTS, timeout: TIMEOUT, allow_private: false }
    }
}

#[cfg(not(web))]
/// Checks a URL before fetching it (the first one and every redirect target).
fn check_url(url: &Url, limits: &Limits, deadline: Instant) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("{} links aren't fetched", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("links with a user name or password aren't fetched".into());
    }
    let host = url.host().ok_or("the link has no host")?;
    if limits.allow_private {
        return Ok(());
    }
    let blocked = || Err("links to local or private network addresses aren't fetched".to_owned());
    match host {
        url::Host::Ipv4(ip) if !is_public(IpAddr::V4(ip)) => return blocked(),
        url::Host::Ipv6(ip) if !is_public(IpAddr::V6(ip)) => return blocked(),
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            if name == "localhost" || name.ends_with(".localhost") {
                return blocked();
            }
            let port = url.port_or_known_default().unwrap_or(80);
            let addrs = resolve(name, port, deadline)?;
            if addrs.is_empty() {
                return Err("host not found".into());
            }
            if addrs.iter().any(|ip| !is_public(*ip)) {
                return blocked();
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(not(web))]
/// Looks `name` up, giving up at `deadline`. The system resolver can't be interrupted, so a slow
/// lookup finishes on its own thread and is ignored.
fn resolve(name: String, port: u16, deadline: Instant) -> Result<Vec<IpAddr>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let addrs = (name.as_str(), port).to_socket_addrs().map(|a| a.map(|a| a.ip()).collect::<Vec<_>>());
        let _ = tx.send(addrs);
    });
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(addrs)) => Ok(addrs),
        Ok(Err(_)) => Err("host not found".into()),
        Err(_) => Err("timed out".into()),
    }
}

/// Whether `ip` is on the public internet (not loopback, private, link-local, CGNAT, multicast,
/// documentation or otherwise reserved).
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let first = ip.segments()[0];
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (first & 0xfe00) == 0xfc00 // unique local
                || (first & 0xffc0) == 0xfe80 // link-local
                || (first == 0x2001 && ip.segments()[1] == 0x0db8)) // documentation
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
        || a >= 240)
}

#[cfg(not(web))]
fn agent(limits: &Limits) -> ureq::Agent {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(USER_AGENT)
        .accept("image/png,image/jpeg,image/gif,image/webp")
        // Redirects are followed by hand so every hop gets checked.
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(limits.timeout))
        .build()
        .into()
}

#[cfg(not(web))]
/// Fetches an image link. Blocking.
pub fn fetch(url: &str, limits: &Limits) -> Result<Vec<u8>, String> {
    let agent = agent(limits);
    let mut url = Url::parse(url).map_err(|e| format!("not a valid link: {e}"))?;
    let deadline = Instant::now() + limits.timeout;
    let mut redirects = 0;
    loop {
        check_url(&url, limits, deadline)?;
        // One deadline for the whole fetch, however many hops it takes.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timed out".into());
        }
        let mut response =
            agent.get(url.as_str()).config().timeout_global(Some(left)).build().call().map_err(describe)?;
        let status = response.status();
        if status.is_redirection() {
            if redirects == limits.max_redirects {
                return Err("too many redirects".into());
            }
            redirects += 1;
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("redirect without a location")?;
            url = url.join(location).map_err(|e| format!("bad redirect: {e}"))?;
            continue;
        }
        if !status.is_success() {
            return Err(format!("the server answered {}", status.as_u16()));
        }
        let declared = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        if declared.is_some_and(|n| n > limits.max_bytes) {
            return Err(too_big(limits));
        }
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(limits.max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("download failed: {e}"))?;
        if bytes.len() as u64 > limits.max_bytes {
            return Err(too_big(limits));
        }
        if image::sniff(&bytes).is_none() {
            return Err("the link isn't a PNG, JPEG, GIF or WebP image".into());
        }
        return Ok(bytes);
    }
}

#[cfg(not(web))]
fn too_big(limits: &Limits) -> String {
    format!("the image is larger than {} MB", limits.max_bytes / (1024 * 1024))
}

#[cfg(not(web))]
fn describe(e: ureq::Error) -> String {
    match e {
        ureq::Error::Timeout(_) => "timed out".into(),
        ureq::Error::HostNotFound => "host not found".into(),
        ureq::Error::Io(e) => format!("couldn't connect: {e}"),
        e => e.to_string(),
    }
}

#[cfg(not(web))]
/// In-memory cache of fetched bytes, oldest evicted first.
#[derive(Default)]
struct Cache {
    bytes: HashMap<String, Arc<[u8]>>,
    order: VecDeque<String>,
    total: usize,
}

#[cfg(not(web))]
impl Cache {
    fn insert(&mut self, url: String, bytes: Arc<[u8]>) {
        if bytes.len() > CACHE_BYTES || self.bytes.contains_key(&url) {
            return;
        }
        self.total += bytes.len();
        self.bytes.insert(url.clone(), bytes);
        self.order.push_back(url);
        while self.total > CACHE_BYTES {
            let Some(old) = self.order.pop_front() else { break };
            if let Some(b) = self.bytes.remove(&old) {
                self.total -= b.len();
            }
        }
    }
}

#[cfg(not(web))]
/// Answers [`crate::Command::FetchLinkImage`] with [`Event::LinkImage`].
pub(crate) struct LinkImages {
    cache: Arc<Mutex<Cache>>,
    /// URLs queued or being fetched, with the id of the request that owns each.
    in_flight: Arc<Mutex<HashMap<String, u64>>>,
    next_id: u64,
    permits: Arc<Semaphore>,
    sink: Sink,
}

#[cfg(not(web))]
impl LinkImages {
    pub fn new(sink: Sink) -> Self {
        Self {
            cache: Arc::default(),
            in_flight: Arc::default(),
            next_id: 0,
            permits: Arc::new(Semaphore::new(CONCURRENT)),
            sink,
        }
    }

    /// Fetches `url` in the background (or answers from the cache). Asking again while a fetch
    /// runs does nothing; the one answer covers both.
    pub fn fetch(&mut self, url: String) {
        if let Some(bytes) = self.cache.lock().unwrap().bytes.get(&url).cloned() {
            (self.sink)(Event::LinkImage { url, result: Ok(bytes) });
            return;
        }
        let id = self.next_id;
        {
            let mut in_flight = self.in_flight.lock().unwrap();
            if in_flight.contains_key(&url) {
                return;
            }
            in_flight.insert(url.clone(), id);
        }
        self.next_id += 1;
        let (cache, in_flight, permits, sink) =
            (self.cache.clone(), self.in_flight.clone(), self.permits.clone(), self.sink.clone());
        tokio::spawn(async move {
            let _permit = permits.acquire_owned().await;
            // Cancelled while it waited: never contact the host, and say nothing.
            if in_flight.lock().unwrap().get(&url) != Some(&id) {
                return;
            }
            let fetched = {
                let url = url.clone();
                tokio::task::spawn_blocking(move || fetch(&url, &Limits::default())).await
            };
            let result = match fetched {
                Ok(Ok(bytes)) => {
                    let bytes: Arc<[u8]> = bytes.into();
                    cache.lock().unwrap().insert(url.clone(), bytes.clone());
                    Ok(bytes)
                }
                Ok(Err(e)) => {
                    tracing::debug!("link image {url}: {e}");
                    Err(e)
                }
                Err(e) => Err(format!("fetch crashed: {e}")),
            };
            {
                let mut in_flight = in_flight.lock().unwrap();
                if in_flight.get(&url) == Some(&id) {
                    in_flight.remove(&url);
                }
            }
            sink(Event::LinkImage { url, result });
        });
    }

    /// Drops queued fetches for `urls` that haven't started. Ones already running finish.
    pub fn cancel(&self, urls: &[String]) {
        let mut in_flight = self.in_flight.lock().unwrap();
        for url in urls {
            in_flight.remove(url);
        }
    }
}

/// The browser build can't fetch linked images yet: a page may only read images from hosts that
/// allow it, and most don't. Every fetch is answered with an error.
#[cfg(web)]
pub(crate) struct LinkImages {
    sink: Sink,
}

#[cfg(web)]
impl LinkImages {
    pub fn new(sink: Sink) -> Self {
        Self { sink }
    }

    pub fn fetch(&mut self, url: String) {
        let result = Err("images from links can't be shown in the browser yet".to_owned());
        (self.sink)(Event::LinkImage { url, result });
    }

    pub fn cancel(&self, _: &[String]) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    fn urls(text: &str) -> Vec<String> {
        image_links(text).into_iter().map(|l| l.url).collect()
    }

    #[test]
    fn finds_image_links_by_extension() {
        assert_eq!(urls("look https://i.example.com/cat.PNG nice"), ["https://i.example.com/cat.PNG"]);
        assert_eq!(urls("http://x.test/a.jpeg?w=200#top"), ["http://x.test/a.jpeg?w=200#top"]);
        assert_eq!(
            urls("https://x.test/a.webp, and https://x.test/b.gif."),
            ["https://x.test/a.webp", "https://x.test/b.gif"]
        );
        assert!(urls("https://x.test/page.html https://x.test/png ftp://x.test/a.png").is_empty());
        assert!(urls("https://x.test/a.svg file:///c:/a.png just text").is_empty());
        assert_eq!(image_links("HTTPS://Img.Example.com/A.jpg")[0].host, "img.example.com");
    }

    #[test]
    fn trims_wrapping_punctuation_and_markdown() {
        assert_eq!(urls("(see https://x.test/a.png)"), ["https://x.test/a.png"]);
        assert_eq!(urls("![cat](https://x.test/cat.gif)"), ["https://x.test/cat.gif"]);
        assert_eq!(urls("<https://x.test/a.jpg>"), ["https://x.test/a.jpg"]);
        assert_eq!(urls("\"https://x.test/a.jpg\""), ["https://x.test/a.jpg"]);
        assert_eq!(urls("https://x.test/File_(1).png"), ["https://x.test/File_(1).png"]);
        assert_eq!(urls("wow!https://x.test/a.png!!"), ["https://x.test/a.png"]);
    }

    #[test]
    fn dedupes_and_caps() {
        let text = (0..10).map(|i| format!("https://x.test/{i}.png https://x.test/0.png ")).collect::<String>();
        assert_eq!(
            urls(&text),
            ["https://x.test/0.png", "https://x.test/1.png", "https://x.test/2.png", "https://x.test/3.png"]
        );
        assert!(urls(&format!("https://x.test/{}.png", "a".repeat(MAX_URL_LEN))).is_empty());
    }

    #[test]
    fn refuses_local_and_odd_urls() {
        let strict = Limits::default();
        let deadline = Instant::now() + strict.timeout;
        let check = |u: &str| check_url(&Url::parse(u).unwrap(), &strict, deadline);
        for bad in [
            "http://127.0.0.1/a.png",
            "http://localhost:8080/a.png",
            "http://printer.localhost/a.png",
            "http://192.168.1.1/a.png",
            "http://10.0.0.8/a.png",
            "http://169.254.169.254/latest/meta-data.png",
            "http://100.64.0.1/a.png",
            "http://[::1]/a.png",
            "http://[fe80::1]/a.png",
            "http://[fd00::1]/a.png",
            "http://[::ffff:192.168.0.1]/a.png",
            "http://0.0.0.0/a.png",
            "https://user:pw@example.com/a.png",
            "ftp://example.com/a.png",
            "file:///etc/a.png",
            "http://no-such-host.invalid/a.png",
        ] {
            assert!(check(bad).is_err(), "{bad} should be refused");
        }
        assert!(check("https://93.184.215.14/a.png").is_ok());
        assert!(is_public("2606:4700::1111".parse().unwrap()));
    }

    /// Serves each canned response once, on a local port. Returns the base URL.
    fn serve(responses: Vec<Vec<u8>>) -> String {
        serve_after(responses, Duration::ZERO)
    }

    /// Like [`serve`], waiting `delay` before each response.
    fn serve_after(responses: Vec<Vec<u8>>, delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                std::thread::sleep(delay);
                let _ = stream.write_all(&response);
            }
        });
        base
    }

    fn response(head: &str, body: &[u8]) -> Vec<u8> {
        let mut r = format!("HTTP/1.1 {head}\r\nConnection: close\r\n\r\n").into_bytes();
        r.extend_from_slice(body);
        r
    }

    fn local() -> Limits {
        Limits { allow_private: true, timeout: Duration::from_secs(5), ..Limits::default() }
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n0000";

    #[test]
    fn fetches_a_real_image() {
        let base = serve(vec![response(&format!("200 OK\r\nContent-Length: {}", PNG.len()), PNG)]);
        assert_eq!(fetch(&format!("{base}/a.png"), &local()).unwrap(), PNG);
    }

    #[test]
    fn refuses_what_isnt_an_image() {
        let html = b"<html>not a picture</html>";
        let base = serve(vec![response(&format!("200 OK\r\nContent-Length: {}", html.len()), html)]);
        assert!(fetch(&format!("{base}/a.png"), &local()).unwrap_err().contains("isn't a PNG"));
    }

    #[test]
    fn enforces_the_size_cap() {
        let limits = Limits { max_bytes: 1024, ..local() };
        // Declared too big: refused before reading.
        let base = serve(vec![response("200 OK\r\nContent-Length: 999999", PNG)]);
        assert!(fetch(&format!("{base}/a.png"), &limits).unwrap_err().contains("larger than"));
        // No length, body runs past the cap.
        let mut body = PNG.to_vec();
        body.resize(4096, 0);
        let base = serve(vec![response("200 OK", &body)]);
        assert!(fetch(&format!("{base}/a.png"), &limits).unwrap_err().contains("larger than"));
    }

    #[test]
    fn follows_a_few_redirects_and_no_more() {
        let hop = |to: &str| response(&format!("302 Found\r\nLocation: {to}\r\nContent-Length: 0"), b"");
        let ok = response(&format!("200 OK\r\nContent-Length: {}", PNG.len()), PNG);
        let base = serve(vec![hop("/b"), hop("/c"), ok.clone()]);
        assert_eq!(fetch(&format!("{base}/a.png"), &local()).unwrap(), PNG);

        let base = serve(vec![hop("/b"), hop("/c"), hop("/d"), hop("/e"), ok]);
        assert!(fetch(&format!("{base}/a.png"), &local()).unwrap_err().contains("too many redirects"));
    }

    #[test]
    fn checks_redirect_targets() {
        let base = serve(vec![response("302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0", b"")]);
        assert!(fetch(&format!("{base}/a.png"), &local()).is_err());
        // The app's limits refuse local addresses outright.
        assert!(fetch("http://127.0.0.1:9/a.png", &Limits::default()).unwrap_err().contains("private"));
    }

    #[test]
    fn one_deadline_covers_every_redirect() {
        let hop = |to: &str| response(&format!("302 Found\r\nLocation: {to}\r\nContent-Length: 0"), b"");
        let ok = response(&format!("200 OK\r\nContent-Length: {}", PNG.len()), PNG);
        // Each hop is quicker than the timeout; all three together aren't.
        let base = serve_after(vec![hop("/b"), hop("/c"), ok], Duration::from_millis(250));
        let limits = Limits { timeout: Duration::from_millis(600), ..local() };
        assert!(fetch(&format!("{base}/a.png"), &limits).is_err());
    }

    #[test]
    fn times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        // Accepts and then says nothing.
        std::thread::spawn(move || {
            let held = listener.accept();
            std::thread::sleep(Duration::from_secs(3));
            drop(held);
        });
        let limits = Limits { timeout: Duration::from_millis(300), ..local() };
        let started = std::time::Instant::now();
        assert!(fetch(&format!("{base}/a.png"), &limits).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn cancelled_fetches_never_start() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink: Sink = {
            let events = events.clone();
            Arc::new(move |e| events.lock().unwrap().push(e))
        };
        let mut links = LinkImages::new(sink);
        // Hold every slot so both requests queue.
        let held = links.permits.clone().acquire_many_owned(CONCURRENT as u32).await.unwrap();
        links.fetch("http://127.0.0.1/kept.png".into());
        links.fetch("http://127.0.0.1/dropped.png".into());
        // Let both get in line for a slot.
        tokio::task::yield_now().await;
        links.cancel(&["http://127.0.0.1/dropped.png".into()]);
        drop(held);
        // Slots go out in order, and each request holds its own until it's done: once every slot is free
        // again, both are finished, however busy the computer is.
        let _all = links.permits.clone().acquire_many_owned(CONCURRENT as u32).await.unwrap();
        let urls: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::LinkImage { url, .. } => Some(url.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(urls, ["http://127.0.0.1/kept.png"]);
    }

    #[test]
    fn cache_stays_bounded() {
        let mut cache = Cache::default();
        let chunk: Arc<[u8]> = vec![0u8; CACHE_BYTES / 3 + 1].into();
        for i in 0..5 {
            cache.insert(format!("u{i}"), chunk.clone());
        }
        assert!(cache.total <= CACHE_BYTES);
        assert!(!cache.bytes.contains_key("u0"));
        assert!(cache.bytes.contains_key("u4"));
    }
}
