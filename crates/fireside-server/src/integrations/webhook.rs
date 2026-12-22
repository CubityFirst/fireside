//! `POST /api/webhooks/<id>/<secret>` on the site, with JSON `{"text": "..."}`.
//!
//! The URL is the password, so nothing here logs a request's path. A wrong secret and a webhook
//! that never was get the same answer.

use std::time::{Duration, Instant};

use bytes::Bytes;
use fireside_proto::integration::{AuthorKind, WebhookId};
use fireside_proto::{MAX_TEXT_LEN, MessageId, emoji};
use http::header::{ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use sha2::{Digest, Sha256};
use tokio::time::timeout;

use super::store::StoredWebhook;
use crate::Ctx;

pub const PATH: &str = "/api/webhooks/";
/// Largest request body. The longest message fits, even with every character escaped as `\u....`
/// in most scripts.
pub const MAX_BODY: usize = 16 * 1024;
/// How long the body has to arrive. (For the headers before it, see `web/site.rs`.)
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

struct Refused {
    status: StatusCode,
    why: String,
    retry: Option<Duration>,
}

fn refuse(status: StatusCode, why: impl Into<String>) -> Refused {
    Refused { status, why: why.into(), retry: None }
}

impl From<anyhow::Error> for Refused {
    fn from(e: anyhow::Error) -> Self {
        tracing::warn!("a webhook request failed: {e:#}");
        refuse(StatusCode::INTERNAL_SERVER_ERROR, "something went wrong on the server")
    }
}

/// Handles a request to anything under [`PATH`].
pub async fn receive<B>(ctx: &Ctx, req: Request<B>) -> Response<Full<Bytes>>
where
    B: http_body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (status, body, retry) = match accept(ctx, req).await {
        Ok(id) => (StatusCode::OK, serde_json::json!({ "id": id }), None),
        Err(r) => (r.status, serde_json::json!({ "error": r.why }), r.retry),
    };
    let mut reply = Response::new(Full::new(Bytes::from(body.to_string())));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if status == StatusCode::METHOD_NOT_ALLOWED {
        headers.insert(ALLOW, HeaderValue::from_static("POST"));
    }
    if let Some(wait) = retry {
        headers.insert(RETRY_AFTER, HeaderValue::from(wait.as_secs_f64().ceil() as u64));
    }
    reply
}

async fn accept<B>(ctx: &Ctx, req: Request<B>) -> Result<MessageId, Refused>
where
    B: http_body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    if req.method() != Method::POST {
        return Err(refuse(StatusCode::METHOD_NOT_ALLOWED, "POST a message here"));
    }
    let (id, secret_hash) = parse(req.uri().path()).ok_or_else(gone)?;
    // Before reading any more of it, and before anyone without the secret can use up its share.
    let hook = check(ctx, id, &secret_hash).await?;

    let headers = req.headers();
    let media_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !media_type.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json") {
        return Err(refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "send JSON, with Content-Type: application/json"));
    }
    let too_large = || refuse(StatusCode::PAYLOAD_TOO_LARGE, format!("the request is over {MAX_BODY} bytes"));
    let length = headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if length.is_some_and(|n| n > MAX_BODY as u64) {
        return Err(too_large());
    }
    let limits = ctx.config().webhooks.clone();
    let now = Instant::now();
    for (name, rate, whose) in [
        (hook.id.to_string(), limits.per_minute, "this webhook has"),
        ("webhooks".to_owned(), limits.server_per_minute, "the server's webhooks have"),
    ] {
        if let Err(wait) = ctx.integrations.limits.take(&name, rate, now) {
            let why = format!("{whose} sent too much; try again later");
            return Err(Refused { status: StatusCode::TOO_MANY_REQUESTS, why, retry: Some(wait) });
        }
    }

    let body = Box::pin(Limited::new(req.into_body(), MAX_BODY));
    let body = match timeout(BODY_TIMEOUT, body.collect()).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(e)) if e.is::<LengthLimitError>() => return Err(too_large()),
        Ok(Err(_)) => return Err(refuse(StatusCode::BAD_REQUEST, "the request broke off")),
        Err(_) => return Err(refuse(StatusCode::REQUEST_TIMEOUT, "the request took too long to arrive")),
    };
    #[derive(serde::Deserialize)]
    struct Message {
        text: String,
    }
    let Some(Message { text }) = super::from_json_object(&body) else {
        return Err(refuse(StatusCode::BAD_REQUEST, r#"send a JSON object like {"text": "hello"}"#));
    };
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_TEXT_LEN {
        return Err(refuse(StatusCode::BAD_REQUEST, format!("text has to be 1 to {MAX_TEXT_LEN} bytes long")));
    }

    // Checked again now that nothing can change until the message is stored: it may have been
    // deleted or given another URL while the request was arriving.
    let _guard = ctx.integrations.lock.lock().await;
    let hook = check(ctx, id, &secret_hash).await?;
    let text = emoji::tag(text, &ctx.config().custom_emoji());
    let message = super::post(ctx, hook.channel, AuthorKind::Webhook, hook.id, &hook.name, &text).await?;
    // It's posted, so a failure from here on mustn't have the sender post it again.
    if let Err(e) = ctx.db.webhook_used(hook.id).await {
        tracing::warn!(webhook = hook.id, "couldn't note when a webhook was last used: {e:#}");
    }
    Ok(message.id)
}

fn gone() -> Refused {
    refuse(StatusCode::NOT_FOUND, "no such webhook; it may have been deleted or given a new URL")
}

/// The webhook's id and the hash of the secret in a path, if it's shaped like one.
fn parse(path: &str) -> Option<(WebhookId, [u8; 32])> {
    let (id, secret) = path.strip_prefix(PATH)?.split_once('/')?;
    let shaped = secret.len() == 43 && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    Some((id.parse().ok().filter(|_| shaped)?, Sha256::digest(secret).into()))
}

/// The webhook, if the secret is its and it isn't paused.
async fn check(ctx: &Ctx, id: WebhookId, secret_hash: &[u8; 32]) -> Result<StoredWebhook, Refused> {
    let stored = ctx.db.webhook_secret_hash(id).await?.ok_or_else(gone)?;
    // Without stopping at the first difference, so the time it takes says nothing.
    let differs = stored.iter().zip(secret_hash).fold(stored.len() ^ 32, |d, (a, b)| d | usize::from(a ^ b));
    if differs != 0 {
        return Err(gone());
    }
    let hook = ctx.db.webhook(id).await?.ok_or_else(gone)?;
    match super::paused(ctx, &hook.owner, &[hook.channel]).await? {
        Some(why) => Err(refuse(StatusCode::FORBIDDEN, format!("this webhook is paused: {why}"))),
        None => Ok(hook),
    }
}
