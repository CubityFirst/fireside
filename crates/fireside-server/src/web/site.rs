//! The site on TCP, in plain HTTP behind an HTTPS proxy: the browser client's files and a little
//! JSON about the server.
//!
//! - `/api/info`: name, MOTD, how many are online, the invite link, and where and how browsers
//!   connect: the WebTransport URL and the hashes of the certificates it presents.
//! - `/icon`: the server icon.
//! - anything else: a file from `web.site_dir` (paths without one fall back to `index.html`), or
//!   a built-in status page when there's no client build.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpListener;

use super::certs::WebCerts;
use crate::Ctx;

struct Site {
    ctx: Arc<Ctx>,
    certs: WebCerts,
    invite: String,
    dir: Option<PathBuf>,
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
    let site = Arc::new(Site { ctx, certs: certs.clone(), invite, dir });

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
            tokio::spawn(async move {
                let served = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tcp), service_fn(move |req| respond(req, site.clone())))
                    .await;
                if let Err(e) = served {
                    tracing::debug!("web connection ended: {e}");
                }
            });
        }
    });
    Ok(())
}

type Reply = Response<Full<Bytes>>;

async fn respond(req: Request<Incoming>, site: Arc<Site>) -> Result<Reply, Infallible> {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return Ok(plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"));
    }
    let path = req.uri().path();
    let reply = match path {
        "/api/info" => info(&site),
        "/icon" => icon(&site).await,
        _ => match &site.dir {
            Some(dir) => static_file(dir, path).await,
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

async fn static_file(dir: &Path, path: &str) -> Reply {
    let Some(rel) = safe_relative(path) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    let mut file = dir.join(&rel);
    if tokio::fs::metadata(&file).await.is_ok_and(|m| m.is_dir()) {
        file = file.join("index.html");
    }
    let bytes = match tokio::fs::read(&file).await {
        Ok(bytes) => bytes,
        // Client-side routes (no file extension) get the app; missing assets get a 404.
        Err(_) if !rel.rsplit('/').next().unwrap_or_default().contains('.') => {
            file = dir.join("index.html");
            match tokio::fs::read(&file).await {
                Ok(bytes) => bytes,
                Err(_) => return plain(StatusCode::NOT_FOUND, "not found"),
            }
        }
        Err(_) => return plain(StatusCode::NOT_FOUND, "not found"),
    };
    let mime = mime_type(&file);
    let mut reply = Response::new(Full::new(Bytes::from(bytes)));
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(mime));
    // Pages always revalidate; the client build stamps its asset URLs with content hashes.
    let cache = if mime.starts_with("text/html") { "no-cache" } else { "public, max-age=3600" };
    reply.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    reply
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

fn escape(text: &str) -> String {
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
    use super::*;

    #[test]
    fn paths_cannot_leave_the_site_folder() {
        assert_eq!(safe_relative("/").as_deref(), Some("index.html"));
        assert_eq!(safe_relative("/app_bg.wasm").as_deref(), Some("app_bg.wasm"));
        assert_eq!(safe_relative("/snippets/rune-abc/x.js").as_deref(), Some("snippets/rune-abc/x.js"));
        for bad in ["/../x", "/a/../../x", "/a//b", "/C:/x", "/a\\..\\x", "/%2e%2e/x", "/.env", "/./x"] {
            assert_eq!(safe_relative(bad), None, "{bad}");
        }
    }

    #[test]
    fn escapes_html() {
        assert_eq!(escape(r#"<b>"Tom" & 'Jerry'</b>"#), "&lt;b&gt;&quot;Tom&quot; &amp; &#39;Jerry&#39;&lt;/b&gt;");
    }
}
