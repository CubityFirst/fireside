//! The site's pages for signing in and out. People see them for a moment at most, unless something
//! goes wrong. Nothing here logs a request's address: tickets and codes are in them.

use std::collections::HashMap;
use std::time::Instant;

use bytes::Bytes;
use fireside_proto::sign_in::{CODE_PARAM, DENIED, ERROR_PARAM, PORT_PARAM};
use http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, HeaderValue, LOCATION, SET_COOKIE};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::Full;
use url::Url;

use super::oidc::Account;
use super::{LINK_LASTS, SignIn, Stage, random};

/// Where all of them are.
pub const PATH: &str = "/auth/";
pub const START: &str = "/auth/start";
/// Registered with the provider, to the letter.
pub const CALLBACK: &str = "/auth/callback";
pub const SIGN_OUT: &str = "/auth/sign-out";
/// Registered with the provider too.
pub const SIGNED_OUT: &str = "/auth/signed-out";

type Reply = Response<Full<Bytes>>;

/// Why someone's stuck on a page, in their words.
struct Problem(StatusCode, &'static str, String);

fn expired() -> Problem {
    let why = "It works once, for ten minutes. Go back to Fireside and start again.".to_owned();
    Problem(StatusCode::GONE, "This link has run out", why)
}

/// Answers a request to anything under [`PATH`].
pub async fn respond<B>(sign_in: &SignIn, req: Request<B>) -> Reply {
    if req.method() != Method::GET {
        return page(StatusCode::METHOD_NOT_ALLOWED, "That doesn't work here", "Open this page in a browser.");
    }
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes()).into_owned().collect();
    let answer = match req.uri().path() {
        START => start(sign_in, &query).await,
        CALLBACK => callback(sign_in, &query, req.headers()).await,
        SIGN_OUT => sign_out(sign_in, &query).await,
        SIGNED_OUT => Ok(signed_out()),
        _ => Err(Problem(StatusCode::NOT_FOUND, "There's nothing here", "Go back to Fireside.".to_owned())),
    };
    answer.unwrap_or_else(|Problem(status, title, why)| page(status, title, &why))
}

/// Sends the browser to the provider.
async fn start(sign_in: &SignIn, query: &HashMap<String, String>) -> Result<Reply, Problem> {
    let ticket = query.get("ticket").ok_or_else(expired)?;
    let port = match query.get(PORT_PARAM) {
        None => None,
        // Always this machine's own. Anywhere else, whoever made the link could collect the code.
        Some(port) => Some(port.parse::<u16>().ok().filter(|p| *p != 0).ok_or_else(expired)?),
    };
    let usable = |links: &[super::Link]| {
        links.iter().position(|l| {
            l.ticket == *ticket && l.made.elapsed() < LINK_LASTS && !matches!(l.stage, Stage::Leaving { .. })
        })
    };
    // Before asking the provider for anything.
    if usable(&sign_in.links.lock().unwrap()).is_none() {
        return Err(expired());
    }
    let (url, attempt) = sign_in.provider.begin().await.map_err(|e| unreachable(sign_in, &e))?;
    let browser = random();
    {
        let mut links = sign_in.links.lock().unwrap();
        let at = usable(&links).ok_or_else(expired)?;
        links[at].stage = Stage::AtProvider { attempt, browser: browser.clone(), port };
    }
    let mut reply = redirect(url.as_str());
    let cookie = cookie(sign_in, &browser, LINK_LASTS.as_secs());
    reply.headers_mut().insert(SET_COOKIE, cookie);
    Ok(reply)
}

/// The browser is back from the provider.
async fn callback(sign_in: &SignIn, query: &HashMap<String, String>, headers: &HeaderMap) -> Result<Reply, Problem> {
    let state = query.get("state").ok_or_else(expired)?;
    let (ticket, attempt, port) = {
        let mut links = sign_in.links.lock().unwrap();
        let link = links.iter_mut().find(|l| {
            l.made.elapsed() < LINK_LASTS
                && matches!(&l.stage, Stage::AtProvider { attempt, browser, .. }
                    if attempt.state.secret() == state && browser_of(sign_in, headers).any(|b| b == browser))
        });
        let link = link.ok_or_else(expired)?;
        // Taken, so an answer counts once.
        match std::mem::replace(&mut link.stage, Stage::Fresh) {
            Stage::AtProvider { attempt, port, .. } => (link.ticket.clone(), attempt, port),
            _ => return Err(expired()),
        }
    };

    let result = async {
        sign_in.provider.check_sender(query.get("iss").map(String::as_str)).await?;
        match (query.get("error"), query.get("code")) {
            (Some(error), _) => Ok(Err(error.clone())),
            (None, Some(code)) => sign_in.provider.finish(code.clone(), attempt).await.map(Ok),
            (None, None) => anyhow::bail!("the answer has neither a code nor an error"),
        }
    }
    .await;
    let (key, value) = match result {
        Ok(Ok(account)) => (CODE_PARAM, keep(sign_in, &ticket, account).ok_or_else(expired)?),
        Ok(Err(error)) => {
            tracing::info!("{} didn't sign someone in: {:?}", sign_in.name, error.chars().take(64).collect::<String>());
            (ERROR_PARAM, if error == "access_denied" { DENIED } else { "failed" }.to_owned())
        }
        Err(e) => {
            tracing::warn!("a sign-in with {} didn't check out: {e:#}", sign_in.name);
            // Each try asks the provider, as this server: it takes a new link.
            sign_in.links.lock().unwrap().retain(|l| l.ticket != ticket);
            (ERROR_PARAM, "failed".to_owned())
        }
    };
    let back = match port {
        Some(port) => format!("http://127.0.0.1:{port}/"),
        None => format!("{}/", sign_in.site),
    };
    let mut back = Url::parse(&back).expect("made of a checked origin or a port");
    back.query_pairs_mut().append_pair(key, &value);
    let mut reply = redirect(back.as_str());
    reply.headers_mut().insert(SET_COOKIE, cookie(sign_in, "", 0));
    Ok(reply)
}

/// Holds on to `account` until its code is handed in.
fn keep(sign_in: &SignIn, ticket: &str, account: Account) -> Option<String> {
    let mut links = sign_in.links.lock().unwrap();
    let link = links.iter_mut().find(|l| l.ticket == ticket)?;
    let code = random();
    // As long again to hand it in as there was to get here.
    link.made = Instant::now();
    link.stage = Stage::Back { code: code.clone(), account };
    Some(code)
}

/// Sends the browser to the provider's own sign-out. They're signed out here already.
async fn sign_out(sign_in: &SignIn, query: &HashMap<String, String>) -> Result<Reply, Problem> {
    let id_token = {
        let ticket = query.get("ticket").ok_or_else(expired)?;
        let mut links = sign_in.links.lock().unwrap();
        let is_it = |l: &super::Link| {
            l.ticket == *ticket && l.made.elapsed() < LINK_LASTS && matches!(l.stage, Stage::Leaving { .. })
        };
        let at = links.iter().position(is_it).ok_or_else(expired)?;
        match links.remove(at).stage {
            Stage::Leaving { id_token } => id_token,
            _ => return Err(expired()),
        }
    };
    match sign_in.provider.sign_out_url(&id_token).await {
        Ok(Some(url)) => Ok(redirect(url.as_str())),
        Ok(None) => Ok(signed_out()),
        Err(e) => {
            tracing::warn!("couldn't sign someone out at {}: {e:#}", sign_in.name);
            let why = format!("You're signed out of this server, but {} couldn't be reached.", sign_in.name);
            Err(Problem(StatusCode::BAD_GATEWAY, "You may still be signed in elsewhere", why))
        }
    }
}

fn signed_out() -> Reply {
    page(StatusCode::OK, "You're signed out", "You can close this page.")
}

fn unreachable(sign_in: &SignIn, e: &anyhow::Error) -> Problem {
    tracing::warn!("couldn't start signing in with {}: {e:#}", sign_in.name);
    let why = format!("{} can't be reached right now. Try again in a moment.", sign_in.name);
    Problem(StatusCode::BAD_GATEWAY, "Signing in isn't working", why)
}

// -------------------------------------------------------------------------------------------------
// Cookies

/// With `__Host-`, browsers only take it over HTTPS and from this very host. Plain HTTP is only
/// ever localhost, where not all of them would.
const SECURE_COOKIE: &str = "__Host-fireside-sign-in";
const LOCAL_COOKIE: &str = "fireside-sign-in";

/// The cookie's name on this site. No other counts: a neighbouring site can set one without the prefix.
fn cookie_name(sign_in: &SignIn) -> &'static str {
    if sign_in.site.starts_with("https://") { SECURE_COOKIE } else { LOCAL_COOKIE }
}

fn cookie(sign_in: &SignIn, value: &str, seconds: u64) -> HeaderValue {
    let name = cookie_name(sign_in);
    let secure = if name == SECURE_COOKIE { " Secure;" } else { "" };
    // Lax, as the provider's redirect comes from another site.
    let cookie = format!("{name}={value}; Path=/; Max-Age={seconds}; HttpOnly;{secure} SameSite=Lax");
    HeaderValue::from_str(&cookie).expect("made of plain characters")
}

fn browser_of<'a>(sign_in: &SignIn, headers: &'a HeaderMap) -> impl Iterator<Item = &'a str> {
    let ours = cookie_name(sign_in);
    let all = headers.get_all(COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'));
    all.filter_map(|pair| pair.trim().split_once('='))
        .filter(move |(name, value)| *name == ours && !value.is_empty())
        .map(|(_, value)| value)
}

// -------------------------------------------------------------------------------------------------
// Answers

fn redirect(to: &str) -> Reply {
    let mut reply = Response::new(Full::default());
    *reply.status_mut() = StatusCode::FOUND;
    reply.headers_mut().insert(LOCATION, HeaderValue::from_str(to).expect("a URL is plain ASCII"));
    reply.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    reply
}

fn page(status: StatusCode, title: &str, what: &str) -> Reply {
    let escape = crate::web::site::escape;
    let html = format!(include_str!("page.html"), title = escape(title), what = escape(what));
    let mut reply = Response::new(Full::new(Bytes::from(html)));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let policy = "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'";
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(policy));
    reply
}
