//! GIF search with [KLIPY](https://klipy.com), for servers that offer it
//! ([`fireside_proto::ServerMsg::GifSearch`]).
//!
//! KLIPY's terms require API calls to come from the user's app, so the client calls KLIPY itself
//! with the server's app key. That shows KLIPY your IP address and what you search for, so the
//! UI only searches when the user allows it. What goes out:
//!
//! - trending or search results, one page at a time ([`PER_PAGE`] GIFs), with
//!   `format_filter=gif` so the answer only lists GIF files
//! - a `customer_id` KLIPY asks for, made by signing the app key with your identity and hashing
//!   the signature: the same for you on every server with that key, and not linkable to your UID
//! - a share event when you send one, which KLIPY uses to rank results
//!
//! Typing doesn't search on every key press: a search waits [`DEBOUNCE`] and is dropped if a
//! newer one arrives meanwhile, and at most [`BURST`] requests go out in a row before they're
//! held to one per [`REFILL`]. The key sits in the URL path, so URLs are never logged and
//! redirects are never followed.

use std::collections::HashMap;
#[cfg(not(web))]
use std::io::Read;
use std::sync::Arc;
#[cfg(not(web))]
use std::sync::Mutex;
#[cfg(not(web))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use fireside_identity::Identity;
use fireside_proto::gifs::{AppKey, GifSearch};
use serde::Deserialize;
use sha2::{Digest, Sha256};
#[cfg(not(web))]
use tokio::time::Instant;
use url::Url;

use crate::{Event, ServerId, Sink};

/// KLIPY's API.
pub const API_BASE: &str = "https://api.klipy.com/api/v1";
/// GIFs per page.
pub const PER_PAGE: u32 = 24;
/// How long typing has to pause before a search goes out.
pub const DEBOUNCE: Duration = Duration::from_millis(350);
/// Requests that may go out back to back.
pub const BURST: u32 = 8;
/// After a burst, one more request per this long.
pub const REFILL: Duration = Duration::from_secs(3);
#[cfg(not(web))]
/// The whole request.
const TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(not(web))]
/// Largest answer read. A page of 24 GIF-only results is about 40 KB.
const MAX_RESPONSE: u64 = 1024 * 1024;
/// Longest search text sent.
pub const MAX_QUERY_CHARS: usize = 100;
/// Largest blurred placeholder decoded from an answer.
const MAX_PLACEHOLDER: usize = 16 * 1024;
#[cfg(not(web))]
/// The same generic agent as linked images: no version, platform or anything per-install.
const USER_AGENT: &str = "Mozilla/5.0 (compatible; link preview)";

/// One GIF file at one size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub url: String,
    pub width: u32,
    pub height: u32,
    /// Bytes, as KLIPY reports it (0 when it didn't say).
    pub size: u64,
}

/// One result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gif {
    /// KLIPY's id for it, used for the share event.
    pub slug: String,
    pub title: String,
    /// Small animated version, for the picker grid.
    pub preview: Media,
    /// What gets sent: its URL becomes the message.
    pub full: Media,
    /// A tiny blurred still (JPEG or PNG bytes) that came inline with the answer, to show
    /// while the preview loads.
    pub placeholder: Option<Arc<[u8]>>,
}

/// One page of results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GifPage {
    pub gifs: Vec<Gif>,
    pub page: u32,
    pub has_next: bool,
}

/// A page of trending GIFs (empty `query`) or search results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub server: ServerId,
    pub search: GifSearch,
    pub query: String,
    /// From 1.
    pub page: u32,
    /// Echoed in [`Event::Gifs`]. A newer request supersedes every older one.
    pub seq: u64,
}

impl Request {
    #[cfg(not(web))]
    fn is_typed_search(&self) -> bool {
        !self.query.trim().is_empty() && self.page <= 1
    }
}

/// Your `customer_id` for KLIPY under `key`: stable, but unlinkable to your UID or to the ids
/// you have under other keys without your secret key.
pub fn customer_id(identity: &Identity, key: &AppKey) -> String {
    let scope = Sha256::new().chain_update(b"fireside klipy customer id\0").chain_update(key.as_str()).finalize();
    let signature = identity.sign_session(&scope);
    hex::encode(&Sha256::digest(signature)[..16])
}

/// `…/{key}/gifs/trending` or `…/{key}/gifs/search` with its parameters.
pub fn list_url(base: &str, request: &Request, customer: &str) -> Result<Url, String> {
    let query: String = request.query.trim().chars().take(MAX_QUERY_CHARS).collect();
    let endpoint = if query.is_empty() { "trending" } else { "search" };
    let mut url = endpoint_url(base, &request.search.app_key, &[endpoint])?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("page", &request.page.max(1).to_string())
            .append_pair("per_page", &PER_PAGE.to_string())
            .append_pair("customer_id", customer)
            .append_pair("format_filter", "gif");
        if !query.is_empty() {
            q.append_pair("q", &query);
        }
        if let Some(filter) = request.search.content_filter {
            q.append_pair("content_filter", filter.as_str());
        }
    }
    Ok(url)
}

/// `…/{key}/gifs/share/{slug}`.
pub fn share_url(base: &str, key: &AppKey, slug: &str) -> Result<Url, String> {
    if slug.is_empty() {
        return Err("no GIF to share".into());
    }
    endpoint_url(base, key, &["share", slug])
}

fn endpoint_url(base: &str, key: &AppKey, rest: &[&str]) -> Result<Url, String> {
    if !key.is_valid() {
        return Err("this server's GIF key isn't valid".into());
    }
    let mut url = Url::parse(base).map_err(|e| format!("bad GIF API address: {e}"))?;
    url.path_segments_mut()
        .map_err(|_| "bad GIF API address".to_owned())?
        .pop_if_empty()
        .push(key.as_str())
        .push("gifs")
        .extend(rest);
    Ok(url)
}

// ---------------------------------------------------------------------------------------------
// Answers

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    result: bool,
    data: Option<AnswerData>,
    errors: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct AnswerData {
    #[serde(default)]
    data: Vec<serde_json::Value>,
    #[serde(default)]
    current_page: u32,
    #[serde(default)]
    has_next: bool,
}

#[derive(Deserialize)]
struct Item {
    slug: String,
    #[serde(default)]
    title: String,
    /// Size (`hd`, `md`, `sm`, `xs`) → format (`gif`, …) → file.
    #[serde(default)]
    file: HashMap<String, HashMap<String, RawMedia>>,
    blur_preview: Option<String>,
}

#[derive(Deserialize)]
struct RawMedia {
    url: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    size: u64,
}

/// Turns KLIPY's answer into a page. Results stay in KLIPY's order; one without a usable GIF
/// file (which `format_filter=gif` shouldn't produce) can't be shown and is left out.
pub fn parse_page(body: &[u8]) -> Result<GifPage, String> {
    let answer: Answer = serde_json::from_slice(body).map_err(|e| format!("KLIPY sent something unexpected: {e}"))?;
    if !answer.result {
        return Err(error_message(answer.errors.as_ref()).unwrap_or_else(|| "KLIPY couldn't search".into()));
    }
    let data = answer.data.ok_or("KLIPY sent no results")?;
    let gifs = data.data.into_iter().filter_map(|v| serde_json::from_value::<Item>(v).ok()).filter_map(gif).collect();
    Ok(GifPage { gifs, page: data.current_page.max(1), has_next: data.has_next })
}

/// The first message in KLIPY's `{"errors": {"message": ["…"]}}`.
fn error_message(errors: Option<&serde_json::Value>) -> Option<String> {
    let errors = errors?;
    let first = errors.get("message").and_then(|m| m.as_array()?.first()?.as_str().map(str::to_owned));
    first.or_else(|| errors.as_str().map(str::to_owned)).map(|m| m.chars().take(200).collect())
}

fn gif(item: Item) -> Option<Gif> {
    let pick = |size: &str| {
        let m = item.file.get(size)?.get("gif")?;
        let url = Url::parse(&m.url).ok().filter(|u| u.scheme() == "https")?;
        Some(Media { url: url.to_string(), width: m.width, height: m.height, size: m.size })
    };
    // The grid wants something small; the message wants something good that the receiving
    // client's linked-image limit still accepts.
    let preview = pick("sm").or_else(|| pick("xs")).or_else(|| pick("md"))?;
    let fits = |m: &Media| m.size <= crate::link_images::MAX_BYTES;
    let full = ["md", "sm", "hd"].into_iter().filter_map(pick).find(fits).unwrap_or_else(|| preview.clone());
    let placeholder = item.blur_preview.as_deref().and_then(decode_data_url);
    let slug = item.slug.chars().take(200).collect();
    Some(Gif { slug, title: item.title.chars().take(200).collect(), preview, full, placeholder })
}

/// Bytes of a small base64 `data:` URL. KLIPY's are labelled JPEG but are sometimes PNG; the
/// image decoder goes by the bytes.
fn decode_data_url(url: &str) -> Option<Arc<[u8]>> {
    let (_, b64) = url.strip_prefix("data:image/")?.split_once(";base64,")?;
    if b64.len() > MAX_PLACEHOLDER * 4 / 3 + 4 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
    fireside_proto::image::sniff(&bytes)?;
    Some(bytes.into())
}

// ---------------------------------------------------------------------------------------------
// Requests

/// One HTTP call to KLIPY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Get(Url),
    /// JSON body.
    Post(Url, String),
}

/// Makes a call and returns the body. Swapped out in tests.
pub type Fetch = Arc<dyn Fn(Call) -> Result<Vec<u8>, String> + Send + Sync>;

#[cfg(not(web))]
/// The real thing: no redirects (the key is in the path), no cookies, a size cap and a timeout.
pub fn http_fetch() -> Fetch {
    Arc::new(|call| {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .user_agent(USER_AGENT)
            .accept("application/json")
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .build()
            .into();
        let response = match call {
            Call::Get(url) => agent.get(url.as_str()).call(),
            Call::Post(url, body) => {
                agent.post(url.as_str()).header("content-type", "application/json").send(body.as_bytes())
            }
        };
        let mut response = response.map_err(|e| match e {
            ureq::Error::Timeout(_) => "KLIPY didn't answer in time".to_owned(),
            ureq::Error::HostNotFound => "couldn't find KLIPY (are you offline?)".to_owned(),
            ureq::Error::Io(e) => format!("couldn't reach KLIPY: {e}"),
            _ => "couldn't reach KLIPY".to_owned(),
        })?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_RESPONSE + 1)
            .read_to_end(&mut body)
            .map_err(|e| format!("KLIPY's answer broke off: {e}"))?;
        if body.len() as u64 > MAX_RESPONSE {
            return Err("KLIPY's answer was too large".into());
        }
        match status {
            200..=299 => Ok(body),
            // KLIPY answers 404 with a JSON reason for a bad key.
            400..=499 if status != 429 => {
                let reason =
                    serde_json::from_slice::<Answer>(&body).ok().and_then(|a| error_message(a.errors.as_ref()));
                Err(reason.unwrap_or_else(|| format!("KLIPY answered {status}")))
            }
            429 => Err("KLIPY says there have been too many searches. Try again in a bit.".into()),
            _ => Err(format!("KLIPY answered {status}")),
        }
    })
}

#[cfg(not(web))]
/// Token bucket: [`BURST`] back to back, then one per [`REFILL`].
#[derive(Debug)]
struct Limiter {
    tokens: f64,
    at: Instant,
}

#[cfg(not(web))]
impl Limiter {
    fn new(now: Instant) -> Self {
        Self { tokens: BURST as f64, at: now }
    }

    /// Takes a token, or says how long until there is one.
    fn take(&mut self, now: Instant) -> Result<(), Duration> {
        let refilled = now.saturating_duration_since(self.at).as_secs_f64() / REFILL.as_secs_f64();
        self.tokens = (self.tokens + refilled).min(BURST as f64);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(REFILL.mul_f64(1.0 - self.tokens))
        }
    }
}

#[cfg(not(web))]
/// Answers [`crate::Command::SearchGifs`] with [`Event::Gifs`], and sends share events.
pub(crate) struct Gifs {
    base: String,
    fetch: Fetch,
    /// Sequence number of the newest request; older ones give up quietly.
    latest: Arc<AtomicU64>,
    limiter: Arc<Mutex<Limiter>>,
    sink: Sink,
}

#[cfg(not(web))]
impl Gifs {
    pub fn new(sink: Sink) -> Self {
        Self::with(API_BASE.into(), http_fetch(), sink)
    }

    pub fn with(base: String, fetch: Fetch, sink: Sink) -> Self {
        Self { base, fetch, latest: Arc::default(), limiter: Arc::new(Mutex::new(Limiter::new(Instant::now()))), sink }
    }

    /// Fetches a page in the background: after [`DEBOUNCE`] for a typed search, and when the
    /// rate limit allows. Nothing is sent, and no answer comes, if a newer request arrives first.
    pub fn search(&self, request: Request, customer: String) {
        let seq = request.seq;
        self.latest.fetch_max(seq, Ordering::SeqCst);
        let (base, fetch, latest, limiter, sink) =
            (self.base.clone(), self.fetch.clone(), self.latest.clone(), self.limiter.clone(), self.sink.clone());
        let current = move || latest.load(Ordering::SeqCst) == seq;
        tokio::spawn(async move {
            if request.is_typed_search() {
                tokio::time::sleep(DEBOUNCE).await;
            }
            loop {
                if !current() {
                    return;
                }
                let wait = limiter.lock().unwrap().take(Instant::now());
                match wait {
                    Ok(()) => break,
                    Err(wait) => tokio::time::sleep(wait).await,
                }
            }
            let key = request.search.app_key.as_str().to_owned();
            let result = match list_url(&base, &request, &customer) {
                Ok(url) => match tokio::task::spawn_blocking(move || fetch(Call::Get(url))).await {
                    Ok(Ok(body)) => parse_page(&body),
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(format!("GIF search crashed: {e}")),
                },
                Err(e) => Err(e),
            };
            // Whatever went wrong, the key doesn't go into a message anyone sees.
            let result = result.map_err(|e| if key.is_empty() { e } else { e.replace(&key, "…") });
            if let Err(e) = &result {
                tracing::debug!("GIF search failed: {e}");
            }
            if current() {
                sink(Event::Gifs { server: request.server, seq, result });
            }
        });
    }

    /// Tells KLIPY a GIF was sent (`query` is what found it, empty for trending). Best effort:
    /// skipped when the rate limit is spent, and failures are ignored.
    pub fn shared(&self, search: &GifSearch, slug: &str, query: &str, customer: String) {
        if self.limiter.lock().unwrap().take(Instant::now()).is_err() {
            return;
        }
        let Ok(url) = share_url(&self.base, &search.app_key, slug) else { return };
        let query: String = query.trim().chars().take(MAX_QUERY_CHARS).collect();
        let body = serde_json::json!({ "customer_id": customer, "q": query }).to_string();
        let fetch = self.fetch.clone();
        tokio::task::spawn_blocking(move || {
            if fetch(Call::Post(url, body)).is_err() {
                tracing::debug!("GIF share event didn't go through");
            }
        });
    }
}

/// The browser build doesn't search yet: every search is answered with an error.
#[cfg(web)]
pub(crate) struct Gifs {
    sink: Sink,
}

#[cfg(web)]
impl Gifs {
    pub fn new(sink: Sink) -> Self {
        Self { sink }
    }

    pub fn search(&self, request: Request, _customer: String) {
        let result = Err("GIF search isn't in the browser yet".to_owned());
        (self.sink)(Event::Gifs { server: request.server, seq: request.seq, result });
    }

    pub fn shared(&self, _: &GifSearch, _: &str, _: &str, _: String) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use fireside_proto::gifs::ContentFilter;
    use std::io::Write;
    use std::net::TcpListener;

    const KEY: &str = "TestKey0123456789abcdefTestKey0123456789abcdefTestKey0123456789a";

    fn search() -> GifSearch {
        GifSearch { app_key: AppKey(KEY.into()), content_filter: None }
    }

    fn request(query: &str, seq: u64) -> Request {
        Request { server: 1, search: search(), query: query.into(), page: 1, seq }
    }

    /// Two results in KLIPY's shape (trimmed, made-up files), plus an item that isn't a GIF.
    const ANSWER: &str = r#"{
      "result": true,
      "data": {
        "data": [
          {"id": 1, "slug": "campfire-dance-abc", "title": "Campfire Dance", "type": "gif", "tags": [],
           "blur_preview": "data:image/jpeg;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
           "file": {
             "hd": {"gif": {"url": "https://static.klipy.com/ii/x/hd.gif", "width": 498, "height": 280, "size": 9000000}},
             "md": {"gif": {"url": "https://static.klipy.com/ii/x/md.gif", "width": 498, "height": 280, "size": 2500000}},
             "sm": {"gif": {"url": "https://static.klipy.com/ii/x/sm.gif", "width": 220, "height": 124, "size": 300000}},
             "xs": {"gif": {"url": "https://static.klipy.com/ii/x/xs.gif", "width": 120, "height": 68, "size": 60000}}
           }},
          {"id": 2, "slug": "huge-only", "title": "", "type": "gif",
           "file": {
             "md": {"gif": {"url": "https://static.klipy.com/ii/y/md.gif", "width": 480, "height": 480, "size": 12000000}},
             "sm": {"gif": {"url": "https://static.klipy.com/ii/y/sm.gif", "width": 220, "height": 220, "size": 900000}}
           }},
          {"id": 3, "type": "ad", "content": "<div>…</div>"},
          {"id": 4, "slug": "insecure", "type": "gif",
           "file": {"sm": {"gif": {"url": "http://static.klipy.com/ii/z/sm.gif", "width": 1, "height": 1}}}}
        ],
        "current_page": 2, "per_page": 24, "has_next": true
      }
    }"#;

    #[test]
    fn maps_klipys_answer() {
        let page = parse_page(ANSWER.as_bytes()).unwrap();
        assert_eq!(page.page, 2);
        assert!(page.has_next);
        let slugs: Vec<&str> = page.gifs.iter().map(|g| g.slug.as_str()).collect();
        assert_eq!(slugs, ["campfire-dance-abc", "huge-only"], "in KLIPY's order; nothing to show for the rest");

        let first = &page.gifs[0];
        assert_eq!(first.title, "Campfire Dance");
        assert_eq!(first.preview.url, "https://static.klipy.com/ii/x/sm.gif");
        assert_eq!((first.preview.width, first.preview.height), (220, 124));
        assert_eq!(first.full.url, "https://static.klipy.com/ii/x/md.gif", "medium is what gets sent");
        assert!(first.placeholder.as_ref().is_some_and(|b| b.starts_with(b"GIF89a")));
        // Medium is over the linked-image limit, so the small one is sent instead.
        assert_eq!(page.gifs[1].full.url, "https://static.klipy.com/ii/y/sm.gif");
        assert!(page.gifs[1].placeholder.is_none());
    }

    #[test]
    fn reports_klipys_errors() {
        let bad_key = r#"{"result":false,"errors":{"message":["The provided API key is invalid."]}}"#;
        assert_eq!(parse_page(bad_key.as_bytes()).unwrap_err(), "The provided API key is invalid.");
        assert!(parse_page(b"<html>").unwrap_err().contains("unexpected"));
        assert!(parse_page(br#"{"result": true}"#).is_err());
    }

    #[test]
    fn builds_urls() {
        let url = list_url(API_BASE, &request("", 1), "cust").unwrap();
        assert_eq!(
            url.as_str(),
            format!(
                "https://api.klipy.com/api/v1/{KEY}/gifs/trending?page=1&per_page=24&customer_id=cust&format_filter=gif"
            )
        );
        let mut r = request("  cats & dogs/?#  ", 1);
        r.page = 3;
        r.search.content_filter = Some(ContentFilter::High);
        let url = list_url(API_BASE, &r, "cust").unwrap();
        assert_eq!(url.path(), format!("/api/v1/{KEY}/gifs/search"));
        let pairs: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs["q"], "cats & dogs/?#");
        assert_eq!(pairs["page"], "3");
        assert_eq!(pairs["content_filter"], "high");
        let long = list_url(API_BASE, &request(&"x".repeat(500), 1), "c").unwrap();
        assert_eq!(long.query_pairs().find(|(k, _)| k == "q").unwrap().1.len(), MAX_QUERY_CHARS);

        let share = share_url(API_BASE, &search().app_key, "a/b?c").unwrap();
        assert_eq!(share.path(), format!("/api/v1/{KEY}/gifs/share/a%2Fb%3Fc"));

        // A server can't steer requests elsewhere with a crafted key.
        let mut evil = request("", 1);
        evil.search.app_key = AppKey("../../../other?x=".into());
        assert!(list_url(API_BASE, &evil, "c").is_err());
    }

    #[test]
    fn customer_ids_are_stable_per_key_and_unlinkable() {
        let me = Identity::generate("me").unwrap();
        let other = Identity::generate("other").unwrap();
        let (k1, k2) = (AppKey(KEY.into()), AppKey(KEY.replace('T', "U")));
        let id = customer_id(&me, &k1);
        assert_eq!(id, customer_id(&me, &k1));
        assert_eq!(id.len(), 32);
        assert_ne!(id, customer_id(&me, &k2));
        assert_ne!(id, customer_id(&other, &k1));
        assert!(!id.contains(&me.uid().to_string()));
    }

    #[test]
    fn limiter_allows_a_burst_then_paces() {
        let start = Instant::now();
        let mut l = Limiter::new(start);
        for _ in 0..BURST {
            assert!(l.take(start).is_ok());
        }
        let wait = l.take(start).unwrap_err();
        assert_eq!(wait, REFILL);
        assert!(l.take(start + REFILL / 2).is_err());
        assert!(l.take(start + REFILL).is_ok());
    }

    type Calls = Arc<Mutex<Vec<Call>>>;

    /// A searcher whose HTTP calls are recorded and answered with [`ANSWER`].
    fn recording() -> (Gifs, Calls, Arc<Mutex<Vec<Event>>>) {
        let calls: Calls = Arc::default();
        let events: Arc<Mutex<Vec<Event>>> = Arc::default();
        let fetch: Fetch = {
            let calls = calls.clone();
            Arc::new(move |call| {
                calls.lock().unwrap().push(call);
                Ok(ANSWER.as_bytes().to_vec())
            })
        };
        let sink: Sink = {
            let events = events.clone();
            Arc::new(move |e| events.lock().unwrap().push(e))
        };
        (Gifs::with(API_BASE.into(), fetch, sink), calls, events)
    }

    fn answered(events: &Arc<Mutex<Vec<Event>>>) -> Vec<u64> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Gifs { seq, result: Ok(_), .. } => Some(*seq),
                _ => None,
            })
            .collect()
    }

    fn queries(calls: &Calls) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| match c {
                Call::Get(url) => url.query_pairs().find(|(k, _)| k == "q").map_or(String::new(), |(_, v)| v.into()),
                Call::Post(url, _) => url.path().to_owned(),
            })
            .collect()
    }

    /// Lets spawned tasks and blocking calls finish while time is paused.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn typing_searches_once_it_pauses() {
        let (gifs, calls, events) = recording();
        // Trending goes out at once.
        gifs.search(request("", 1), "c".into());
        settle().await;
        assert_eq!(queries(&calls), [""]);
        // "c", "ca", "cat" typed 100 ms apart: only "cat" is searched, DEBOUNCE after it.
        for (i, q) in ["c", "ca", "cat"].into_iter().enumerate() {
            gifs.search(request(q, 2 + i as u64), "c".into());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(queries(&calls), [""], "nothing while typing");
        tokio::time::sleep(DEBOUNCE).await;
        settle().await;
        assert_eq!(queries(&calls), ["", "cat"]);
        assert_eq!(answered(&events), [1, 4]);
    }

    #[tokio::test(start_paused = true)]
    async fn stale_answers_are_dropped() {
        let events: Arc<Mutex<Vec<Event>>> = Arc::default();
        let sink: Sink = {
            let events = events.clone();
            Arc::new(move |e| events.lock().unwrap().push(e))
        };
        // The first call is slow; a newer request lands while it runs.
        let slow: Fetch = Arc::new(|call| {
            if matches!(&call, Call::Get(u) if !u.as_str().contains("q=")) {
                std::thread::sleep(Duration::from_millis(200));
            }
            Ok(ANSWER.as_bytes().to_vec())
        });
        let gifs = Gifs::with(API_BASE.into(), slow, sink);
        gifs.search(request("", 1), "c".into());
        // Let it start its call (no sleeping: paused time waits for blocking calls).
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        gifs.search(request("dog", 2), "c".into());
        tokio::time::sleep(DEBOUNCE).await;
        for _ in 0..50 {
            settle().await;
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(answered(&events), [2], "the older answer arrived late and was dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_holds_requests_back() {
        let (gifs, calls, _) = recording();
        // Paging through trending doesn't debounce, so it hits the limit.
        for seq in 1..=BURST as u64 + 2 {
            let mut r = request("", seq);
            r.page = seq as u32;
            gifs.search(r, "c".into());
            settle().await;
        }
        assert_eq!(calls.lock().unwrap().len(), BURST as usize);
        // The last one goes out once a token comes back; the one before it was superseded.
        tokio::time::sleep(REFILL).await;
        settle().await;
        assert_eq!(calls.lock().unwrap().len(), BURST as usize + 1);
        tokio::time::sleep(REFILL * 3).await;
        settle().await;
        assert_eq!(calls.lock().unwrap().len(), BURST as usize + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn share_events_post_the_query() {
        let (gifs, calls, _) = recording();
        gifs.shared(&search(), "campfire-dance-abc", " fire ", "cust".into());
        settle().await;
        let calls = calls.lock().unwrap();
        let Call::Post(url, body) = &calls[0] else { panic!("expected a POST") };
        assert_eq!(url.path(), format!("/api/v1/{KEY}/gifs/share/campfire-dance-abc"));
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body, serde_json::json!({"customer_id": "cust", "q": "fire"}));
    }

    #[tokio::test(start_paused = true)]
    async fn errors_never_show_the_key() {
        let events: Arc<Mutex<Vec<Event>>> = Arc::default();
        let sink: Sink = {
            let events = events.clone();
            Arc::new(move |e| events.lock().unwrap().push(e))
        };
        let leaky: Fetch = Arc::new(|call| match call {
            Call::Get(url) => Err(format!("failed: {url}")),
            Call::Post(..) => Ok(Vec::new()),
        });
        let gifs = Gifs::with(API_BASE.into(), leaky, sink);
        gifs.search(request("", 1), "c".into());
        settle().await;
        let events = events.lock().unwrap();
        let Some(Event::Gifs { result: Err(e), .. }) = events.first() else { panic!("expected an error") };
        assert!(!e.contains(KEY), "{e}");
    }

    /// Serves one canned HTTP response on a local port and returns the base URL and the request
    /// it got.
    fn serve(response: Vec<u8>) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = stream.write_all(&response);
        });
        (base, rx)
    }

    fn http(head: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
    }

    #[test]
    fn talks_http() {
        let (base, got) = serve(http("200 OK", ANSWER));
        let url = list_url(&base, &request("fire", 1), "cust").unwrap();
        let page = parse_page(&http_fetch()(Call::Get(url)).unwrap()).unwrap();
        assert_eq!(page.gifs.len(), 2);
        let head = got.recv().unwrap();
        assert!(head.starts_with(&format!("GET /api/v1/{KEY}/gifs/search?")), "{head}");
        assert!(head.to_ascii_lowercase().contains("user-agent: mozilla/5.0 (compatible; link preview)"), "{head}");

        let (base, _) = serve(http(
            "404 Not Found",
            r#"{"result":false,"errors":{"message":["The provided API key is invalid."]}}"#,
        ));
        let url = list_url(&base, &request("", 1), "c").unwrap();
        assert_eq!(http_fetch()(Call::Get(url)).unwrap_err(), "The provided API key is invalid.");

        // Redirects aren't followed: the key is in the path.
        let (base, _) = serve(http("302 Found\r\nLocation: http://example.com/", ""));
        let url = list_url(&base, &request("", 1), "c").unwrap();
        assert!(http_fetch()(Call::Get(url)).is_err());
    }
}
