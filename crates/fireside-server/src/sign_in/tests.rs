//! Signing in, against a provider on this machine that signs its tokens with a key made here.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use fireside_identity::Identity;
use fireside_identity::backup::{Backup, RecoveryCode};
use fireside_proto::sign_in::{CODE_PARAM, Code, DENIED, ERROR_PARAM, Found, PORT_PARAM, SINCE};
use fireside_proto::{
    ClientMsg, PROTOCOL_VERSION, Permissions, RejectReason, RoleId, ServerMsg, read_frame, sign_in, timeouts,
    write_frame,
};
use hmac::{Hmac, KeyInit, Mac};
use http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use openidconnect::core::{CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey};
use openidconnect::{JsonWebKeyId, PrivateSigningKey};
use rsa::pkcs1::EncodeRsaPrivateKey;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::backups::HandedIn;
use super::oidc::Account;
use super::pages::{self, respond};
use super::store::Outcome;
use super::{LINK_EXPIRED, SignIn};
use crate::conn::tests::{Device, Server, server};
use crate::db::now;

const ID: &str = "the-client";
/// With characters that Basic auth has to escape.
const SECRET: &str = "sk_a/secret+with:odd characters";
const SITE: &str = "https://chat.example.com";
const PORT: &str = "50123";

/// Making one takes a while, so every test uses the same two.
fn key() -> String {
    let key = rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
    key.to_pkcs1_pem(rsa::pkcs1::LineEnding::LF).unwrap().to_string()
}
static KEY: LazyLock<String> = LazyLock::new(key);
static OTHER_KEY: LazyLock<String> = LazyLock::new(key);

fn signing_key(pem: &str) -> CoreRsaPrivateSigningKey {
    CoreRsaPrivateSigningKey::from_pem(pem, Some(JsonWebKeyId::new("one".into()))).unwrap()
}

/// How the provider makes its next token.
struct Making {
    /// Claims to put over the right ones. `null` takes one out.
    claims: Value,
    key: &'static LazyLock<String>,
    alg: &'static str,
}

impl Default for Making {
    fn default() -> Self {
        Self { claims: json!({}), key: &KEY, alg: "RS256" }
    }
}

#[derive(Default)]
struct Provider {
    issuer: String,
    making: Making,
    /// The key it says it signs with, if it isn't [`KEY`].
    published: Option<&'static LazyLock<String>>,
    /// The parameters the browser last came with.
    asked: HashMap<String, String>,
    /// The code it was sent back with.
    code: Option<String>,
    /// Requests to each path.
    hits: HashMap<String, usize>,
}

impl Provider {
    /// Starts one on a port of its own.
    async fn start() -> Arc<Mutex<Self>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let provider = Arc::new(Mutex::new(Self { issuer, ..Default::default() }));
        let shared = provider.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                let service = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                    let shared = shared.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let body = body.collect().await.unwrap().to_bytes();
                        let (status, answer) = shared.lock().unwrap().answer(&parts, &body);
                        let answer = Full::new(Bytes::from(answer.to_string()));
                        let reply = Response::builder().status(status).header(CONTENT_TYPE, "application/json");
                        Ok::<_, std::convert::Infallible>(reply.body(answer).unwrap())
                    }
                });
                tokio::spawn(
                    hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service),
                );
            }
        });
        provider
    }

    fn answer(&mut self, parts: &http::request::Parts, body: &[u8]) -> (StatusCode, Value) {
        let issuer = &self.issuer;
        *self.hits.entry(parts.uri.path().to_owned()).or_default() += 1;
        match parts.uri.path() {
            "/.well-known/openid-configuration" => (
                StatusCode::OK,
                json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "jwks_uri": format!("{issuer}/jwks"),
                    "end_session_endpoint": format!("{issuer}/sign-out"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["RS256"],
                    "authorization_response_iss_parameter_supported": true,
                }),
            ),
            "/jwks" => {
                let key = signing_key(self.published.unwrap_or(&KEY));
                (StatusCode::OK, json!({ "keys": [key.as_verification_key()] }))
            }
            "/token" => self.token(parts, body),
            _ => (StatusCode::NOT_FOUND, json!({})),
        }
    }

    fn token(&mut self, parts: &http::request::Parts, body: &[u8]) -> (StatusCode, Value) {
        let form: HashMap<String, String> = url::form_urlencoded::parse(body).into_owned().collect();
        let escape = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let basic = format!("Basic {}", STANDARD.encode(format!("{}:{}", escape(ID), escape(SECRET))));
        assert_eq!(parts.headers[AUTHORIZATION], basic.as_str());
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["redirect_uri"], self.asked["redirect_uri"]);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"]));
        assert_eq!(challenge, self.asked["code_challenge"]);
        if self.code.take().as_ref() != Some(&form["code"]) {
            return (StatusCode::BAD_REQUEST, json!({ "error": "invalid_grant" }));
        }
        (
            StatusCode::OK,
            json!({ "access_token": "at", "token_type": "Bearer", "expires_in": 3600, "id_token": self.id_token() }),
        )
    }

    fn id_token(&self) -> String {
        let mut claims = json!({
            "iss": self.issuer,
            "aud": ID,
            "sub": "sub-1",
            "iat": now(),
            "exp": now() + 3600,
            "nonce": self.asked["nonce"],
            "name": "Ash",
            "email": "ash@example.com",
            "roles": ["user"],
            "groups": [],
        });
        let all = claims.as_object_mut().unwrap();
        for (name, value) in self.making.claims.as_object().unwrap() {
            all.insert(name.clone(), value.clone());
        }
        all.retain(|_, v| !v.is_null());
        let part = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
        let header = json!({ "alg": self.making.alg, "typ": "JWT", "kid": "one" });
        let signed = format!("{}.{}", part(&header), part(&claims));
        let signature = match self.making.alg {
            "RS256" => signing_key(self.making.key)
                .sign(&CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256, signed.as_bytes())
                .unwrap(),
            // What anyone who has the secret can sign, and what nobody has to.
            "HS256" => {
                let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
                mac.update(signed.as_bytes());
                mac.finalize().into_bytes().to_vec()
            }
            _ => Vec::new(),
        };
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
    }
}

/// A Fireside server that signs people in with a [`Provider`].
struct World {
    s: Server,
    provider: Arc<Mutex<Provider>>,
}

struct Settings {
    required: bool,
    admins: bool,
    groups: &'static [(&'static str, &'static str)],
    site: &'static str,
}

impl Default for Settings {
    fn default() -> Self {
        Self { required: false, admins: true, groups: &[], site: SITE }
    }
}

fn sign_in(issuer: &str, settings: &Settings) -> SignIn {
    let mut config = crate::config::Config::default();
    config.oidc.issuer = issuer.to_owned();
    config.oidc.name = "Example".into();
    config.oidc.site_url = settings.site.into();
    config.oidc.required = settings.required;
    config.oidc.admins = settings.admins;
    config.oidc.groups = settings.groups.iter().map(|(g, r)| (g.to_string(), r.to_string())).collect();
    SignIn::new(&config, ID.into(), SECRET.into()).unwrap()
}

/// A page the browser was given: its status, where it was sent on to, and the cookie it got.
struct Page {
    status: StatusCode,
    to: Option<Url>,
    cookie: Option<String>,
    text: String,
}

impl Page {
    fn to(&self) -> &Url {
        self.to.as_ref().unwrap_or_else(|| panic!("sent on, not {}: {}", self.status, self.text))
    }

    fn param(&self, name: &str) -> Option<String> {
        self.to().query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
    }
}

impl World {
    async fn new(settings: Settings) -> Self {
        let mut s = server().await;
        let provider = Provider::start().await;
        let sign_in = sign_in(&provider.lock().unwrap().issuer, &settings);
        Arc::get_mut(&mut s.ctx).unwrap().sign_in = Some(sign_in);
        Self { s, provider }
    }

    fn sign_in(&self) -> &SignIn {
        self.s.ctx.sign_in.as_ref().unwrap()
    }

    fn making(&self, claims: Value) {
        self.provider.lock().unwrap().making = Making { claims, ..Default::default() };
    }

    async fn get(&self, address: &str, cookie: Option<&str>) -> Page {
        let url = Url::parse(address).unwrap();
        assert_eq!(url.origin().ascii_serialization(), self.sign_in().site);
        let mut req = Request::get(&url[url::Position::BeforePath..]);
        if let Some(cookie) = cookie {
            req = req.header(COOKIE, cookie);
        }
        let reply = respond(self.sign_in(), req.body(()).unwrap()).await;
        let header = |name| reply.headers().get(name).map(|v| v.to_str().unwrap().to_owned());
        let (status, to) = (reply.status(), header(LOCATION).map(|to| Url::parse(&to).unwrap()));
        let cookie = header(SET_COOKIE);
        let text = String::from_utf8(reply.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        Page { status, to, cookie, text }
    }

    /// Opens `link` and signs in at the provider. Returns where that sends the browser, and its cookie.
    async fn at_provider(&self, link: &str) -> (Url, String) {
        let page = self.get(link, None).await;
        let mut provider = self.provider.lock().unwrap();
        assert_eq!(page.to()[..url::Position::AfterPath], format!("{}/authorize", provider.issuer));
        provider.asked = page.to().query_pairs().into_owned().collect();
        let code = super::random();
        provider.code = Some(code.clone());
        let mut back = Url::parse(&provider.asked["redirect_uri"]).unwrap();
        back.query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &provider.asked["state"])
            .append_pair("iss", &provider.issuer);
        let cookie = page.cookie.unwrap();
        (back, cookie.split(';').next().unwrap().to_owned())
    }

    /// Goes all the way through with a link for `uid`, on a device whose app listens on [`PORT`].
    async fn browse(&self, uid: &str) -> Page {
        let link = format!("{}&{PORT_PARAM}={PORT}", self.sign_in().start(uid));
        let (back, cookie) = self.at_provider(&link).await;
        self.get(back.as_str(), Some(&cookie)).await
    }

    /// The code `uid` comes back with, with these claims.
    async fn code(&self, uid: &str, claims: Value) -> String {
        self.making(claims);
        self.browse(uid).await.param(CODE_PARAM).expect("a code")
    }

    /// Whether a token made like this is taken.
    async fn takes(&self, claims: Value) -> bool {
        self.making(claims);
        self.outcome().await
    }

    async fn outcome(&self) -> bool {
        let page = self.browse("ash").await;
        match (page.param(CODE_PARAM), page.param(ERROR_PARAM)) {
            (Some(code), None) => self.redeem("ash", &code).await.is_some(),
            (None, Some(error)) => {
                assert_eq!(error, "failed");
                false
            }
            _ => panic!("{}", page.to()),
        }
    }

    /// Signs `device` in with `claims`, and returns what it heard.
    async fn signs_in(&self, device: &mut Device, uid: &str, claims: Value) -> Vec<ServerMsg> {
        let code = self.code(uid, claims).await;
        self.hand_in(device, &code, false).await
    }

    /// Who `uid` can sign in as with `code`.
    async fn redeem(&self, uid: &str, code: &str) -> Option<Account> {
        match self.s.ctx.redeem(uid, &Code { code: code.into(), as_new: false }).await.unwrap()? {
            HandedIn::Account(account) => Some(account),
            HandedIn::Found(found) => panic!("{found:?}"),
        }
    }

    async fn role(&self, name: &str) -> RoleId {
        let id = self.s.ctx.db.create_role(name, None, Permissions::NONE, false, false).await.unwrap();
        self.s.ctx.reload_roles().await.unwrap();
        id
    }

    async fn roles_of(&self, uid: &str) -> Vec<RoleId> {
        let mut roles = self.s.ctx.db.member_roles(uid).await.unwrap();
        roles.sort_unstable();
        roles
    }

    /// Makes `uid`'s sign-in run out.
    async fn run_out(&self, uid: &str) {
        let ago = now() - 1;
        let set = sqlx::query("UPDATE sign_ins SET expires_at = ? WHERE uid = ?").bind(ago).bind(uid);
        assert_eq!(set.execute(&self.s.ctx.db.pool).await.unwrap().rows_affected(), 1);
    }

    /// What the server makes of its database when it starts with these settings.
    async fn restart(&mut self, settings: Option<Settings>) {
        let ctx = Arc::get_mut(&mut self.s.ctx).expect("nobody's connected");
        let issuer = self.provider.lock().unwrap().issuer.clone();
        ctx.sign_in = settings.map(|settings| sign_in(&issuer, &settings));
        ctx.settle_sign_ins().await.unwrap();
    }

    /// Connects as `identity` for real, and returns its first message with those that came right after.
    async fn knock(&self, identity: &Identity, version: u32, code: Option<String>) -> Vec<ServerMsg> {
        let (theirs, ours, _endpoints) = crate::bulk::tests::connection().await;
        let keying = b"what the signature covers";
        let hello = ClientMsg::Hello {
            version,
            public_key: identity.public_key(),
            counter: identity.counter(),
            nickname: "ash".into(),
            avatar: None,
            signature: identity.sign_session(keying).to_vec(),
            privilege_key: None,
            profile: Default::default(),
            sign_in: code.map(|code| Code { code, as_new: false }),
        };
        let (mut send, mut recv) = ours.open_bi().await.unwrap();
        write_frame(&mut send, &hello).await.unwrap();
        let ctx = self.s.ctx.clone();
        tokio::spawn(async move {
            let (send, mut recv) = theirs.accept_bi().await.unwrap();
            let hello = read_frame(&mut recv).await.unwrap();
            crate::conn::session(crate::link::Link::quic(theirs), send, recv, hello, keying, ctx).await
        });
        let mut heard = Vec::new();
        while let Ok(Ok(msg)) = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut recv)).await {
            // Always sent, after everything about signing in.
            let last = matches!(msg, ServerMsg::VideoLimits(_) | ServerMsg::Rejected(_));
            heard.push(msg);
            if last {
                return heard;
            }
        }
        panic!("the connection ended early: {heard:?}")
    }
}

fn state(msgs: &[ServerMsg]) -> Option<sign_in::SignIn> {
    msgs.iter().rev().find_map(|m| if let ServerMsg::SignIn(state) = m { Some(state.clone()) } else { None })
}

fn failure(msgs: &[ServerMsg]) -> Option<&str> {
    msgs.iter().find_map(|m| if let ServerMsg::SignInFailed { message } = m { Some(message.as_str()) } else { None })
}

fn rejection(msgs: &[ServerMsg]) -> Option<&RejectReason> {
    msgs.iter().find_map(|m| if let ServerMsg::Rejected(reason) = m { Some(reason) } else { None })
}

// -------------------------------------------------------------------------------------------------
// The browser's side

#[tokio::test]
async fn the_provider_is_asked_as_it_wants_to_be() {
    let w = World::new(Settings::default()).await;
    let link = w.sign_in().start("ash");
    let (_, cookie) = w.at_provider(&link).await;
    {
        let provider = w.provider.lock().unwrap();
        let asked = |name: &str| provider.asked[name].as_str();
        assert_eq!(asked("client_id"), ID);
        assert_eq!(asked("response_type"), "code");
        assert_eq!(asked("redirect_uri"), format!("{SITE}/auth/callback"));
        assert_eq!(asked("code_challenge_method"), "S256");
        assert_eq!(asked("scope"), "openid profile email roles groups");
        assert!(asked("state").len() >= 16 && asked("nonce").len() >= 16);
        assert!(!provider.asked.values().any(|v| v.contains("sk_")), "the secret isn't for browsers");
    }
    assert!(cookie.starts_with("__Host-"), "{cookie}");
    let again = w.get(&link, None).await.cookie.unwrap();
    for part in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/"] {
        assert!(again.contains(part), "{part} in {again}");
    }
    let provider = w.provider.lock().unwrap();
    assert_eq!(provider.hits["/.well-known/openid-configuration"], 1, "kept for the second");
}

#[tokio::test]
async fn a_good_token_signs_in_who_it_says() {
    let w = World::new(Settings::default()).await;
    let claims = json!({ "name": " Ash\u{7} Ketchum ", "roles": ["user", "admin"], "groups": ["family"] });
    w.making(claims);
    let page = w.browse("ash").await;
    assert_eq!(page.to()[..url::Position::AfterPath], format!("http://127.0.0.1:{PORT}/"));
    assert!(page.cookie.as_ref().unwrap().contains("Max-Age=0"), "it's of no more use");
    let account = w.redeem("ash", &page.param(CODE_PARAM).unwrap()).await.unwrap();
    assert_eq!((account.sub.as_str(), account.name.as_str()), ("sub-1", "Ash Ketchum"));
    assert!(account.admin);
    assert_eq!(account.groups, ["family"]);
}

#[tokio::test]
async fn claims_the_provider_leaves_out_give_nothing() {
    let w = World::new(Settings::default()).await;
    let code = w.code("ash", json!({ "name": null, "roles": null, "groups": null, "email": null })).await;
    let account = w.redeem("ash", &code).await.unwrap();
    assert_eq!(account.name, "");
    assert!(!account.admin && account.groups.is_empty());
}

#[tokio::test]
async fn tokens_that_dont_check_out_are_refused() {
    let w = World::new(Settings::default()).await;
    assert!(w.takes(json!({})).await, "or the rest says nothing");
    assert!(!w.takes(json!({ "iss": "https://elsewhere.example" })).await, "issuer");
    assert!(!w.takes(json!({ "aud": "another-client" })).await, "audience");
    assert!(!w.takes(json!({ "aud": [ID, "another-client"] })).await, "more than one audience");
    assert!(!w.takes(json!({ "azp": "another-client" })).await, "authorized party");
    assert!(!w.takes(json!({ "exp": now() - 1 })).await, "expiry");
    assert!(!w.takes(json!({ "exp": null })).await, "no expiry");
    assert!(!w.takes(json!({ "nonce": "another" })).await, "nonce");
    assert!(!w.takes(json!({ "nonce": null })).await, "no nonce");
    assert!(!w.takes(json!({ "sub": null })).await, "nobody");
    assert!(!w.takes(json!({ "at_hash": "AAAAAAAAAAAAAAAAAAAAAA" })).await, "another access token");
    let right = URL_SAFE_NO_PAD.encode(&Sha256::digest("at")[..16]);
    assert!(w.takes(json!({ "at_hash": right })).await);

    let made = |making| {
        w.provider.lock().unwrap().making = making;
        w.outcome()
    };
    assert!(!made(Making { key: &OTHER_KEY, ..Default::default() }).await, "somebody else's signature");
    assert!(!made(Making { alg: "none", ..Default::default() }).await, "no signature");
    assert!(!made(Making { alg: "HS256", ..Default::default() }).await, "signed with the client secret");
    assert!(made(Making::default()).await);
}

#[tokio::test]
async fn being_turned_away_is_told_apart_from_trouble() {
    let w = World::new(Settings::default()).await;
    for (error, told) in [("access_denied", DENIED), ("server_error", "failed")] {
        let link = format!("{}&{PORT_PARAM}={PORT}", w.sign_in().start("ash"));
        let (mut back, cookie) = w.at_provider(&link).await;
        let (state, iss) = {
            let provider = w.provider.lock().unwrap();
            (provider.asked["state"].clone(), provider.issuer.clone())
        };
        back.query_pairs_mut().clear().extend_pairs([("error", error), ("state", &state), ("iss", &iss)]);
        let page = w.get(back.as_str(), Some(&cookie)).await;
        assert_eq!(page.param(ERROR_PARAM).as_deref(), Some(told));
        assert_eq!(page.param(CODE_PARAM), None);
    }
    assert_eq!(w.provider.lock().unwrap().hits.get("/token"), None);
}

#[tokio::test]
async fn an_answer_only_counts_once_in_the_browser_that_asked() {
    let w = World::new(Settings::default()).await;
    let link = w.sign_in().start("ash");
    let (back, cookie) = w.at_provider(&link).await;
    let gone = |page: Page| assert_eq!((page.status, page.to), (StatusCode::GONE, None));

    gone(w.get(back.as_str(), None).await);
    gone(w.get(back.as_str(), Some("__Host-fireside-sign-in=another")).await);
    // Under the name that a neighbouring site could set.
    gone(w.get(back.as_str(), Some(cookie.trim_start_matches("__Host-"))).await);
    let changed = |name: &str, to: &str| {
        let pairs: Vec<(String, String)> = back.query_pairs().into_owned().collect();
        let mut url = back.clone();
        url.query_pairs_mut().clear().extend_pairs(pairs.iter().map(|(k, v)| (k, if k == name { to } else { v })));
        url
    };
    gone(w.get(changed("state", "another").as_str(), Some(&cookie)).await);

    // The real one, among other cookies. To the site itself, with no app listening.
    let page = w.get(back.as_str(), Some(&format!("a=b; {cookie}; c"))).await;
    assert_eq!(page.to()[..url::Position::AfterPath], format!("{SITE}/"));
    assert!(page.param(CODE_PARAM).is_some());
    gone(w.get(back.as_str(), Some(&cookie)).await);

    // Another provider's answer (RFC 9207), and one that doesn't say whose it is.
    for wrong in ["https://elsewhere.example", ""] {
        let (back, cookie) = w.at_provider(&w.sign_in().start("ash")).await;
        let pairs: Vec<(String, String)> = back.query_pairs().into_owned().collect();
        let mut url = back.clone();
        let pairs = pairs.iter().filter(|(k, _)| k != "iss" || !wrong.is_empty());
        url.query_pairs_mut().clear().extend_pairs(pairs.map(|(k, v)| (k, if k == "iss" { wrong } else { v })));
        let page = w.get(url.as_str(), Some(&cookie)).await;
        assert_eq!(page.param(ERROR_PARAM).as_deref(), Some("failed"));
    }
}

#[tokio::test]
async fn a_link_cant_send_the_code_to_anywhere_else() {
    let w = World::new(Settings::default()).await;
    for port in ["0", "65536", "80@evil.example", "", "-1"] {
        let page = w.get(&format!("{}&{PORT_PARAM}={port}", w.sign_in().start("ash")), None).await;
        assert_eq!(page.status, StatusCode::GONE, "{port}");
    }
    for made_up in ["?ticket=x", "?ticket=", ""] {
        assert_eq!(w.get(&format!("{SITE}{}{made_up}", pages::START), None).await.status, StatusCode::GONE);
    }
    assert_eq!(w.get(&format!("{SITE}/auth/else"), None).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_code_works_once_and_for_the_identity_that_asked() {
    let w = World::new(Settings::default()).await;
    let code = w.code("ash", json!({})).await;
    assert_eq!(w.redeem("misty", &code).await, None);
    assert!(w.redeem("ash", &code).await.is_some(), "misty's try didn't use it up");
    assert_eq!(w.redeem("ash", &code).await, None);
}

#[tokio::test]
async fn links_dont_pile_up() {
    let w = World::new(Settings::default()).await;
    let theirs = w.sign_in().start("misty");
    let mine: Vec<String> = (0..10).map(|_| w.sign_in().start("ash")).collect();
    assert_eq!(w.sign_in().links.lock().unwrap().len(), super::MAX_LINKS_EACH + 1);
    assert_eq!(w.get(&mine[0], None).await.status, StatusCode::GONE);
    assert_eq!(w.get(&mine[9], None).await.status, StatusCode::FOUND);
    assert_eq!(w.get(&theirs, None).await.status, StatusCode::FOUND);
}

/// However many ask for links and leave them, whoever is at the provider or back from it can finish.
#[tokio::test]
async fn a_flood_of_links_doesnt_get_in_the_way() {
    let w = World::new(Settings::default()).await;
    let code = w.code("misty", json!({})).await;
    let (back, cookie) = w.at_provider(&w.sign_in().start("ash")).await;
    // Their own app asking again and again, and strangers.
    for n in 0..super::MAX_LINKS + 10 {
        w.sign_in().start("ash");
        w.sign_in().start(&format!("stranger {n}"));
    }
    let links = w.sign_in().links.lock().unwrap().len();
    assert!(links <= super::MAX_LINKS, "{links}");
    assert!(w.get(back.as_str(), Some(&cookie)).await.param(CODE_PARAM).is_some());
    assert!(w.redeem("misty", &code).await.is_some());
}

#[tokio::test]
async fn a_link_asks_the_provider_about_one_answer() {
    let w = World::new(Settings::default()).await;
    let link = w.sign_in().start("ash");
    let (mut back, cookie) = w.at_provider(&link).await;
    let pairs: Vec<(String, String)> = back.query_pairs().into_owned().collect();
    let junk = pairs.iter().map(|(k, v)| (k.as_str(), if k == "code" { "junk" } else { v.as_str() }));
    back.query_pairs_mut().clear().extend_pairs(junk);
    assert_eq!(w.get(back.as_str(), Some(&cookie)).await.param(ERROR_PARAM).as_deref(), Some("failed"));
    assert_eq!(w.get(&link, None).await.status, StatusCode::GONE);
    assert_eq!(w.provider.lock().unwrap().hits["/token"], 1);
}

#[tokio::test]
async fn a_key_the_provider_only_just_changed_to_is_fetched() {
    let w = World::new(Settings::default()).await;
    assert!(w.outcome().await);
    {
        let mut provider = w.provider.lock().unwrap();
        provider.published = Some(&OTHER_KEY);
        provider.making = Making { key: &OTHER_KEY, ..Default::default() };
    }
    assert!(w.outcome().await);
    assert_eq!(w.provider.lock().unwrap().hits["/jwks"], 2);
    // And the old one is no good any more.
    w.making(json!({}));
    assert!(!w.outcome().await);
}

#[tokio::test]
async fn a_provider_in_trouble_isnt_asked_by_everyone() {
    let mut w = World::new(Settings::default()).await;
    let issuer = format!("{}/nothing", w.provider.lock().unwrap().issuer);
    Arc::get_mut(&mut w.s.ctx).unwrap().sign_in = Some(sign_in(&issuer, &Settings::default()));
    for _ in 0..3 {
        assert_eq!(w.get(&w.sign_in().start("ash"), None).await.status, StatusCode::BAD_GATEWAY);
    }
    assert_eq!(w.provider.lock().unwrap().hits["/nothing/.well-known/openid-configuration"], 1);
}

#[tokio::test]
async fn an_account_isnt_logged_with_its_token() {
    let w = World::new(Settings::default()).await;
    let code = w.code("ash", json!({})).await;
    let account = w.redeem("ash", &code).await.unwrap();
    let shown = format!("{account:?}");
    assert!(shown.contains("sub-1") && !shown.contains(&account.id_token), "{shown}");
}

#[tokio::test]
async fn on_localhost_the_cookie_is_one_browsers_take_over_http() {
    let w = World::new(Settings { site: "http://localhost:7780/", ..Default::default() }).await;
    let page = w.get(&w.sign_in().start("ash"), None).await;
    let cookie = page.cookie.as_ref().unwrap();
    assert!(!cookie.contains("Secure") && !cookie.starts_with("__Host-"), "{cookie}");
    assert_eq!(
        page.to().query_pairs().find(|(k, _)| k == "redirect_uri").unwrap().1,
        "http://localhost:7780/auth/callback"
    );
}

#[tokio::test]
async fn an_unreachable_provider_says_so() {
    let mut w = World::new(Settings::default()).await;
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);
    Arc::get_mut(&mut w.s.ctx).unwrap().sign_in = Some(sign_in(&issuer, &Settings::default()));
    let page = w.get(&w.sign_in().start("ash"), None).await;
    assert_eq!(page.status, StatusCode::BAD_GATEWAY);
    assert!(page.text.contains("Example can&#39;t be reached"), "{}", page.text);
}

#[test]
fn settings_that_would_leak_the_secret_are_refused() {
    let make = |issuer: &str, site: &str| {
        let mut config = crate::config::Config::default();
        config.oidc.issuer = issuer.into();
        config.oidc.site_url = site.into();
        SignIn::new(&config, ID.into(), SECRET.into())
    };
    assert!(make("http://auth.example.com", SITE).is_err());
    assert!(make("https://auth.example.com", "http://chat.example.com").is_err());
    assert!(make("", SITE).is_err());
    let good = make("https://auth.example.com", SITE).unwrap();
    assert_eq!(good.name(), "auth.example.com", "its host, without a name");
    assert!(!good.describe().contains("sk_"));
}

// -------------------------------------------------------------------------------------------------
// What it does to an identity

/// The Administrator role the first migration makes.
const ADMIN: RoleId = 1;
const NONE: [RoleId; 0] = [];

#[tokio::test]
async fn the_provider_s_admins_are_administrators_while_signed_in() {
    let w = World::new(Settings::default()).await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    let mut misty = Device::connect(&w.s.ctx, "misty", false).await;
    misty.received();

    let heard = w.signs_in(&mut ash, "ash", json!({ "roles": ["user"] })).await;
    let signed_in =
        sign_in::SignIn { provider: "Example".into(), required: false, account: Some("Ash".into()), backup: None };
    assert_eq!(state(&heard), Some(signed_in));
    assert_eq!(w.roles_of("ash").await, NONE);
    assert!(misty.received().is_empty(), "nobody else's business");

    w.signs_in(&mut ash, "ash", json!({ "roles": ["user", "admin"] })).await;
    assert_eq!(w.roles_of("ash").await, [ADMIN]);
    assert_eq!(w.s.ctx.hub.user(ash.session()).unwrap().roles, [ADMIN], "at once");
    let told = misty.received();
    assert!(told.iter().any(|m| matches!(m, ServerMsg::MemberUpdated(m) if m.uid == "ash" && m.roles == [ADMIN])));

    // Read again at the next sign-in.
    w.signs_in(&mut ash, "ash", json!({ "roles": ["user"] })).await;
    assert_eq!(w.roles_of("ash").await, NONE);
    assert_eq!(w.s.ctx.hub.user(ash.session()).unwrap().roles, NONE);
}

#[tokio::test]
async fn admins_can_be_left_out_of_it() {
    let w = World::new(Settings { admins: false, ..Default::default() }).await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    w.signs_in(&mut ash, "ash", json!({ "roles": ["admin"], "groups": ["admin", "Admin"] })).await;
    assert_eq!(w.roles_of("ash").await, NONE);
}

#[tokio::test]
async fn groups_give_the_roles_they_re_set_to_and_unknown_ones_nothing() {
    let groups = &[("family", "Family"), ("staff", "no such role")];
    let w = World::new(Settings { groups, ..Default::default() }).await;
    let (family, by_hand) = (w.role("family").await, w.role("Friends").await);
    let mut ash = Device::with_roles(&w.s.ctx, "ash", &[by_hand]).await;

    w.signs_in(&mut ash, "ash", json!({ "groups": ["staff", "Friends", "FAMILY", "Admin"] })).await;
    assert_eq!(w.roles_of("ash").await, [by_hand], "none of those is set to a role here");
    w.signs_in(&mut ash, "ash", json!({ "groups": ["other", "family"] })).await;
    assert_eq!(w.roles_of("ash").await, [family, by_hand]);
    w.signs_in(&mut ash, "ash", json!({ "groups": [] })).await;
    assert_eq!(w.roles_of("ash").await, [by_hand], "given by hand, so it stays");
}

#[tokio::test]
async fn a_role_given_by_hand_outlasts_the_sign_in() {
    let w = World::new(Settings { groups: &[("family", "Family")], ..Default::default() }).await;
    let family = w.role("Family").await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    w.signs_in(&mut ash, "ash", json!({ "groups": ["family"] })).await;
    // Taken by hand, it's back with the next sign-in; given by hand, it's theirs.
    w.s.ctx.db.set_member_role("ash", family, false).await.unwrap();
    assert_eq!(w.roles_of("ash").await, NONE);
    w.signs_in(&mut ash, "ash", json!({ "groups": ["family"] })).await;
    assert_eq!(w.roles_of("ash").await, [family]);
    w.s.ctx.db.set_member_role("ash", family, true).await.unwrap();
    ash.send(ClientMsg::SignOut).await;
    assert_eq!(w.roles_of("ash").await, [family]);
}

#[tokio::test]
async fn signing_out_ends_it_here_and_at_the_provider() {
    let w = World::new(Settings::default()).await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    let mut phone = Device::connect(&w.s.ctx, "ash", false).await;
    w.signs_in(&mut ash, "ash", json!({ "roles": ["admin"] })).await;
    assert!(state(&phone.received()).unwrap().account.is_some());

    ash.send(ClientMsg::SignOut).await;
    let heard = ash.received();
    assert_eq!(state(&heard).unwrap().account, None);
    assert_eq!(state(&phone.received()).unwrap().account, None);
    assert_eq!(w.roles_of("ash").await, NONE);
    let url = heard.iter().find_map(|m| if let ServerMsg::SignedOut { url } = m { Some(url) } else { None }).unwrap();

    let page = w.get(url, None).await;
    assert_eq!(page.to()[..url::Position::AfterPath], format!("{}/sign-out", w.provider.lock().unwrap().issuer));
    assert_eq!(page.param("id_token_hint").unwrap().split('.').count(), 3);
    assert_eq!(page.param("client_id").as_deref(), Some(ID));
    assert_eq!(page.param("post_logout_redirect_uri").unwrap(), format!("{SITE}/auth/signed-out"));
    assert_eq!(w.get(url, None).await.status, StatusCode::GONE, "once");
    let done = w.get(&format!("{SITE}/auth/signed-out"), None).await;
    assert!(done.text.contains("signed out"));

    ash.send(ClientMsg::SignOut).await;
    assert_eq!(ash.received(), [ServerMsg::SignedOut { url: String::new() }], "they already are, but it's waiting");
}

#[tokio::test]
async fn a_bad_code_changes_nothing() {
    let w = World::new(Settings::default()).await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    let theirs = w.code("misty", json!({ "roles": ["admin"] })).await;
    ash.received();
    for code in ["", "made up", &theirs] {
        ash.send(ClientMsg::FinishSignIn(Code { code: code.into(), as_new: false })).await;
        assert_eq!(failure(&ash.received()), Some(LINK_EXPIRED));
    }
    assert_eq!(w.roles_of("ash").await, NONE);
}

#[tokio::test]
async fn a_sign_in_runs_out() {
    let w = World::new(Settings::default()).await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    w.signs_in(&mut ash, "ash", json!({ "roles": ["admin"] })).await;
    w.s.ctx.check_sign_ins().await.unwrap();
    assert!(ash.received().is_empty(), "not yet");
    w.run_out("ash").await;
    w.s.ctx.check_sign_ins().await.unwrap();
    assert_eq!(state(&ash.received()).unwrap().account, None);
    assert_eq!(w.roles_of("ash").await, NONE);
    assert!(w.s.ctx.hub.user(ash.session()).is_some(), "they may stay");
}

#[tokio::test]
async fn a_banned_person_s_account_doesnt_let_a_new_identity_in() {
    let w = World::new(Settings::default()).await;
    let mut old = Device::connect(&w.s.ctx, "old", false).await;
    let mut other = Device::connect(&w.s.ctx, "other", false).await;
    w.signs_in(&mut old, "old", json!({})).await;
    w.signs_in(&mut other, "other", json!({})).await;
    old.send(ClientMsg::SignOut).await;
    w.s.ctx.db.ban("old", "spam").await.unwrap();

    let mut new = Device::connect(&w.s.ctx, "new", false).await;
    let heard = w.signs_in(&mut new, "new", json!({ "roles": ["admin"] })).await;
    let said = failure(&heard).unwrap();
    assert!(said.contains("banned") && said.contains("spam"), "{said}");
    assert_eq!(w.roles_of("new").await, NONE);
    assert_eq!(failure(&w.signs_in(&mut new, "new", json!({ "sub": "sub-2" })).await), None, "another account");
    // One that had the account before the ban isn't banned with it.
    assert_eq!(failure(&w.signs_in(&mut other, "other", json!({})).await), None);
}

/// A timeout is no easier to get out of than a ban: not by signing in again, nor with the account on
/// a new identity.
#[tokio::test]
async fn a_timed_out_person_s_account_doesnt_let_a_new_identity_in() {
    let w = World::new(Settings::default()).await;
    let ctx = &w.s.ctx;
    let mut old = Device::connect(ctx, "old", false).await;
    let mut other = Device::connect(ctx, "other", false).await;
    w.signs_in(&mut old, "old", json!({})).await;
    w.signs_in(&mut other, "other", json!({})).await;
    let time_out = async |left: i64| {
        ctx.db.set_timeout("old", 7200, "calm down", None, now() - 7200 + left).await.unwrap().unwrap();
        ctx.sync_timeouts(now()).await.unwrap();
    };
    time_out(7200).await;

    // They come and go as they like, and it's still on.
    old.send(ClientMsg::SignOut).await;
    assert_eq!(failure(&w.signs_in(&mut old, "old", json!({ "roles": ["admin"] })).await), None);
    assert_eq!(w.roles_of("old").await, [ADMIN]);
    assert!(ctx.timeouts.is("old") && ctx.acting_permissions(&ctx.hub.user(old.session()).unwrap()).is_empty());
    old.send(ClientMsg::SignOut).await;

    let mut new = Device::connect(ctx, "new", false).await;
    let heard = w.signs_in(&mut new, "new", json!({ "roles": ["admin"] })).await;
    let why =
        "Another identity with that account is timed out here for 2 hours. Use that one, or try again after that.";
    assert_eq!(failure(&heard), Some(why));
    assert_eq!(w.roles_of("new").await, NONE);
    assert!(state(&heard).is_none(), "nothing changed");
    assert_eq!(failure(&w.signs_in(&mut new, "new", json!({ "sub": "sub-2" })).await), None, "another account");
    // One that had the account before isn't timed out with it, as with a ban.
    assert_eq!(failure(&w.signs_in(&mut other, "other", json!({})).await), None);
    // Its time is up, whether or not anything has noticed.
    ctx.db.set_timeout("old", 7200, "", None, now() - 7200).await.unwrap().unwrap();
    assert_eq!(failure(&w.signs_in(&mut new, "new", json!({})).await), None);
}

#[tokio::test]
async fn sign_ins_outlast_a_restart_that_doesnt_change_them() {
    let groups = &[("family", "Family")];
    let mut w = World::new(Settings { groups, ..Default::default() }).await;
    let family = w.role("Family").await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    w.signs_in(&mut ash, "ash", json!({ "roles": ["admin"], "groups": ["family"] })).await;
    drop(ash);

    w.restart(Some(Settings { groups, ..Default::default() })).await;
    assert_eq!(w.roles_of("ash").await, [ADMIN, family]);
    assert!(w.s.ctx.sign_in_state("ash").await.unwrap().unwrap().account.is_some());
    // The group was taken out of the settings.
    w.restart(Some(Settings::default())).await;
    assert_eq!(w.roles_of("ash").await, [ADMIN]);
    w.restart(None).await;
    assert_eq!(w.roles_of("ash").await, NONE, "sign-in was turned off");
    assert_eq!(w.s.ctx.sign_in_state("ash").await.unwrap(), None);
}

#[tokio::test]
async fn another_provider_s_accounts_arent_this_one_s() {
    let w = World::new(Settings::default()).await;
    let ctx = &w.s.ctx;
    ctx.db.upsert_user("ash", &[0; 32], "ash", 8).await.unwrap();
    let account = super::Account {
        sub: "sub-1".into(),
        name: "Ash".into(),
        admin: true,
        groups: vec![],
        id_token: "a.b.c".into(),
    };
    let done = ctx.db.sign_in("ash", "https://old.example", &account, &[ADMIN], now() + 100).await.unwrap();
    assert_eq!(done, Outcome::SignedIn { roles: true });
    assert_eq!(ctx.sign_in_state("ash").await.unwrap().unwrap().account, None);
    ctx.settle_sign_ins().await.unwrap();
    assert_eq!(w.roles_of("ash").await, NONE);
}

// -------------------------------------------------------------------------------------------------
// Connecting

#[tokio::test]
async fn a_server_can_let_only_people_who_signed_in_connect() {
    let w = World::new(Settings { required: true, ..Default::default() }).await;
    let ash = Identity::generate("ash").unwrap();
    let uid = ash.uid().to_string();

    let heard = w.knock(&ash, PROTOCOL_VERSION, None).await;
    let Some(RejectReason::SignInRequired { provider, url }) = rejection(&heard) else { panic!("{heard:?}") };
    assert_eq!(provider, "Example");
    assert!(w.s.ctx.db.member(&uid).await.unwrap().is_none(), "nobody was here");
    let old = w.knock(&ash, SINCE - 1, None).await;
    assert!(matches!(rejection(&old), Some(RejectReason::VersionMismatch { .. })), "{old:?}");

    // The link from the refusal, all the way round.
    w.making(json!({ "roles": ["admin"] }));
    let (back, cookie) = w.at_provider(&format!("{url}&{PORT_PARAM}={PORT}")).await;
    let code = w.get(back.as_str(), Some(&cookie)).await.param(CODE_PARAM).unwrap();
    let other = Identity::generate("misty").unwrap();
    let theirs = w.knock(&other, PROTOCOL_VERSION, Some(code.clone())).await;
    assert!(matches!(rejection(&theirs), Some(RejectReason::SignInRequired { .. })), "{theirs:?}");
    let heard = w.knock(&ash, PROTOCOL_VERSION, Some(code)).await;
    let ServerMsg::Welcome { users, .. } = &heard[0] else { panic!("{heard:?}") };
    assert_eq!(users.iter().find(|u| u.uid == uid).unwrap().roles, [ADMIN], "from the start");
    assert_eq!(state(&heard).unwrap().account.as_deref(), Some("Ash"));

    let again = w.knock(&ash, PROTOCOL_VERSION, None).await;
    assert_eq!(state(&again).unwrap().account.as_deref(), Some("Ash"), "without another sign-in");
    let old = w.knock(&ash, SINCE - 1, None).await;
    assert!(matches!(old[0], ServerMsg::Welcome { .. }) && state(&old).is_none(), "{old:?}");

    w.run_out(&uid).await;
    let heard = w.knock(&ash, PROTOCOL_VERSION, None).await;
    assert!(matches!(rejection(&heard), Some(RejectReason::SignInRequired { .. })));
}

#[tokio::test]
async fn where_its_required_nobody_stays_without() {
    let w = World::new(Settings { required: true, ..Default::default() }).await;
    let mut ash = Device::connect(&w.s.ctx, "ash", false).await;
    let mut misty = Device::connect(&w.s.ctx, "misty", false).await;
    w.signs_in(&mut ash, "ash", json!({})).await;
    w.signs_in(&mut misty, "misty", json!({ "sub": "sub-2" })).await;
    let here = |d: &Device| w.s.ctx.hub.user(d.session()).is_some();
    w.s.ctx.check_sign_ins().await.unwrap();
    assert!(here(&ash) && here(&misty));

    ash.send(ClientMsg::SignOut).await;
    assert!(ash.received().iter().any(|m| matches!(m, ServerMsg::SignedOut { .. })), "before it's closed");
    assert!(!here(&ash) && here(&misty));
    w.run_out("misty").await;
    w.s.ctx.check_sign_ins().await.unwrap();
    assert!(!here(&misty));
}

#[tokio::test]
async fn a_banned_identity_hears_that_and_not_to_sign_in() {
    let w = World::new(Settings { required: true, ..Default::default() }).await;
    let ash = Identity::generate("ash").unwrap();
    let uid = ash.uid().to_string();
    let code = w.code(&uid, json!({})).await;
    w.knock(&ash, PROTOCOL_VERSION, Some(code)).await;
    w.s.ctx.db.ban(&uid, "spam").await.unwrap();
    w.s.ctx.db.end_sign_in(&uid).await.unwrap();
    let heard = w.knock(&ash, PROTOCOL_VERSION, None).await;
    assert!(matches!(rejection(&heard), Some(RejectReason::Banned { .. })), "{heard:?}");

    // Nor does their account get a new identity in.
    let new = Identity::generate("new").unwrap();
    let code = w.code(&new.uid().to_string(), json!({})).await;
    let heard = w.knock(&new, PROTOCOL_VERSION, Some(code)).await;
    assert!(matches!(rejection(&heard), Some(RejectReason::Banned { reason }) if reason == "spam"), "{heard:?}");
}

#[tokio::test]
async fn without_a_provider_nothing_is_offered() {
    let s = server().await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    ash.received();
    ash.send(ClientMsg::StartSignIn).await;
    assert_eq!(failure(&ash.received()), Some(super::NOT_OFFERED));
    ash.send(ClientMsg::FinishSignIn(Code { code: "x".into(), as_new: false })).await;
    assert_eq!(failure(&ash.received()), Some(super::NOT_OFFERED));
    ash.send(ClientMsg::SignOut).await;
    assert_eq!(ash.received(), [ServerMsg::SignedOut { url: String::new() }]);
}

// -------------------------------------------------------------------------------------------------
// Sealed copies, and coming back with one

/// An identity with a sealed copy of itself.
struct Person {
    identity: Identity,
    uid: String,
    code: RecoveryCode,
    backup: Backup,
}

impl Person {
    fn new(name: &str) -> Self {
        let identity = Identity::generate(name).unwrap();
        let code = RecoveryCode::generate().unwrap();
        let backup = Backup::seal(&identity, &code, 1000).unwrap();
        Self { uid: identity.uid().to_string(), identity, code, backup }
    }

    fn at(&self, made_at: i64) -> Vec<u8> {
        Backup::seal(&self.identity, &self.code, made_at).unwrap().as_bytes().to_vec()
    }
}

fn found(msgs: &[ServerMsg]) -> Option<&[Found]> {
    msgs.iter().find_map(|m| match m {
        ServerMsg::IdentityFound { found } | ServerMsg::Rejected(RejectReason::IdentityFound { found, .. }) => {
            Some(found.as_slice())
        }
        _ => None,
    })
}

fn complaint(msgs: &[ServerMsg]) -> Option<&str> {
    msgs.iter().find_map(|m| if let ServerMsg::BackupRefused { message } = m { Some(message.as_str()) } else { None })
}

impl World {
    /// `person` signs in with `claims` and leaves their sealed copy.
    async fn leaves_backup(&self, person: &Person, claims: Value) -> Device {
        let mut device = Device::connect(&self.s.ctx, &person.uid, false).await;
        assert_eq!(failure(&self.signs_in(&mut device, &person.uid, claims).await), None);
        let backup = person.backup.as_bytes().to_vec();
        device.send(ClientMsg::StoreBackup { backup: backup.clone() }).await;
        assert_eq!(state(&device.received()).unwrap().backup, Some(backup));
        device
    }

    async fn hand_in(&self, device: &mut Device, code: &str, as_new: bool) -> Vec<ServerMsg> {
        device.received();
        device.send(ClientMsg::FinishSignIn(Code { code: code.into(), as_new })).await;
        device.received()
    }
}

#[tokio::test]
async fn a_sealed_copy_is_kept_for_the_account_and_told_to_every_device() {
    let w = World::new(Settings::default()).await;
    let ash = Person::new("ash");
    let mut phone = Device::connect(&w.s.ctx, &ash.uid, false).await;
    phone.send(ClientMsg::StoreBackup { backup: ash.at(1000) }).await;
    assert!(complaint(&phone.received()).is_some(), "there's no account to keep it for");
    let mut pc = w.leaves_backup(&ash, json!({})).await;
    assert_eq!(state(&phone.received()).unwrap().backup, Some(ash.backup.as_bytes().to_vec()));

    // The newest counts, whichever comes last.
    let newer = ash.at(2000);
    for sent in [&newer, &ash.at(1500)] {
        phone.send(ClientMsg::StoreBackup { backup: sent.clone() }).await;
        assert_eq!(state(&pc.received()).unwrap().backup.as_ref(), Some(&newer));
    }

    // Only for as long as they're signed in, but kept for when they are again.
    pc.send(ClientMsg::SignOut).await;
    assert_eq!(state(&pc.received()).unwrap().backup, None);
    assert_eq!(state(&w.signs_in(&mut pc, &ash.uid, json!({})).await).unwrap().backup.as_ref(), Some(&newer));
    // It goes along to another account, and an older one still doesn't replace it.
    assert_eq!(w.account_of_backup(&ash.uid).await, "sub-1");
    let other = state(&w.signs_in(&mut pc, &ash.uid, json!({ "sub": "sub-2" })).await).unwrap();
    assert_eq!(other.backup.as_ref(), Some(&newer));
    assert_eq!(w.account_of_backup(&ash.uid).await, "sub-2");
    pc.send(ClientMsg::StoreBackup { backup: ash.at(1500) }).await;
    assert_eq!(state(&pc.received()).unwrap().backup.as_ref(), Some(&newer));

    // Of two made at once, the same one wins in either order.
    let [a, b] = [ash.at(3000), ash.at(3000)];
    let winner = a.clone().max(b.clone());
    for sent in [&a, &b, &a] {
        pc.send(ClientMsg::StoreBackup { backup: sent.clone() }).await;
    }
    assert_eq!(state(&pc.received()).unwrap().backup, Some(winner));
}

#[tokio::test]
async fn a_removed_copy_isnt_offered() {
    let w = World::new(Settings::default()).await;
    let (ash, new) = (Person::new("ash"), Person::new("new"));
    let mut pc = w.leaves_backup(&ash, json!({})).await;
    let gone = Backup::removed(&ash.identity, 2000).as_bytes().to_vec();
    pc.send(ClientMsg::StoreBackup { backup: gone.clone() }).await;
    // Another device that still has the old one hears that it's gone.
    pc.send(ClientMsg::StoreBackup { backup: ash.at(1500) }).await;
    assert_eq!(state(&pc.received()).unwrap().backup, Some(gone));
    let mut device = Device::connect(&w.s.ctx, &new.uid, false).await;
    let heard = w.signs_in(&mut device, &new.uid, json!({})).await;
    assert!(found(&heard).is_none() && state(&heard).unwrap().account.is_some());
}

#[tokio::test]
async fn the_proof_of_work_comes_back_too() {
    let w = World::new(Settings::default()).await;
    let (mut ash, new) = (Person::new("ash"), Person::new("new"));
    drop(w.leaves_backup(&ash, json!({})).await);
    let (sealed, level) = (ash.identity.counter(), ash.identity.security_level());
    ash.identity.improve_to(level + 1);
    assert_ne!(ash.identity.counter(), sealed);
    w.knock(&ash.identity, PROTOCOL_VERSION, None).await;
    let mut device = Device::connect(&w.s.ctx, &new.uid, false).await;
    let heard = w.signs_in(&mut device, &new.uid, json!({})).await;
    assert_eq!(found(&heard).unwrap()[0].counter, ash.identity.counter());
}

impl World {
    async fn account_of_backup(&self, uid: &str) -> String {
        let row: (String,) = sqlx::query_as("SELECT sub FROM identity_backups WHERE uid = ?")
            .bind(uid)
            .fetch_one(&self.s.ctx.db.pool)
            .await
            .unwrap();
        row.0
    }
}

#[tokio::test]
async fn only_your_own_sealed_copy_is_taken() {
    let w = World::new(Settings::default()).await;
    let (ash, misty) = (Person::new("ash"), Person::new("misty"));
    let mut device = w.leaves_backup(&ash, json!({})).await;
    let mut forged = ash.at(5000);
    *forged.last_mut().unwrap() ^= 1;
    for bad in [misty.at(5000), forged, vec![], vec![1; 5000]] {
        device.send(ClientMsg::StoreBackup { backup: bad }).await;
        assert!(complaint(&device.received()).is_some());
    }
    assert_eq!(w.s.ctx.db.backup(&ash.uid).await.unwrap().unwrap(), ash.backup.as_bytes());
    assert_eq!(w.s.ctx.db.backup(&misty.uid).await.unwrap(), None);
}

#[tokio::test]
async fn one_account_cant_fill_the_disk() {
    let w = World::new(Settings::default()).await;
    let people: Vec<Person> = (0..17).map(|_| Person::new("ash")).collect();
    for person in &people[..16] {
        let mut device = Device::connect(&w.s.ctx, &person.uid, false).await;
        let code = w.code(&person.uid, json!({})).await;
        w.hand_in(&mut device, &code, true).await;
        device.send(ClientMsg::StoreBackup { backup: person.at(1) }).await;
        assert!(state(&device.received()).unwrap().backup.is_some());
    }
    let last = &people[16];
    let mut device = Device::connect(&w.s.ctx, &last.uid, false).await;
    let code = w.code(&last.uid, json!({})).await;
    w.hand_in(&mut device, &code, true).await;
    device.send(ClientMsg::StoreBackup { backup: last.at(1) }).await;
    assert!(complaint(&device.received()).unwrap().contains("16"));
    // Those that are there can still be replaced.
    let mut device = Device::connect(&w.s.ctx, &people[0].uid, false).await;
    let newer = people[0].at(2);
    device.send(ClientMsg::StoreBackup { backup: newer.clone() }).await;
    assert_eq!(state(&device.received()).unwrap().backup, Some(newer.clone()));

    // Nor by way of another account. Its owner hears that it isn't kept.
    let mut device = w.leaves_backup(last, json!({ "sub": "sub-2" })).await;
    let code = w.code(&last.uid, json!({})).await;
    assert_eq!(state(&w.hand_in(&mut device, &code, true).await).unwrap().backup, None);
    device.send(ClientMsg::StoreBackup { backup: last.at(1) }).await;
    assert!(complaint(&device.received()).unwrap().contains("16"));
    // Signing in again with the full account costs nobody theirs.
    let mut device = Device::connect(&w.s.ctx, &people[0].uid, false).await;
    let code = w.code(&people[0].uid, json!({})).await;
    assert_eq!(state(&w.hand_in(&mut device, &code, false).await).unwrap().backup, Some(newer));
}

/// The app hands a code in again if the connection went before it had an answer.
#[tokio::test]
async fn a_code_handed_in_twice_isnt_a_failure_if_it_worked() {
    let w = World::new(Settings { required: true, ..Default::default() }).await;
    let ash = Person::new("ash");
    let code = w.code(&ash.uid, json!({})).await;
    for _ in 0..2 {
        let heard = w.knock(&ash.identity, PROTOCOL_VERSION, Some(code.clone())).await;
        assert_eq!(failure(&heard), None);
        assert!(state(&heard).unwrap().account.is_some());
    }
}

#[tokio::test]
async fn on_a_new_device_the_account_brings_the_identity_back() {
    let w = World::new(Settings { required: true, ..Default::default() }).await;
    let ash = Person::new("ash");
    drop(w.leaves_backup(&ash, json!({ "roles": ["admin"] })).await);
    w.run_out(&ash.uid).await;

    // A new device, with a new identity of its own. Nothing happens to that one.
    let new = Person::new("new");
    w.making(json!({ "roles": ["admin"] }));
    let code = w.browse(&new.uid).await.param(CODE_PARAM).unwrap();
    let heard = w.knock(&new.identity, PROTOCOL_VERSION, Some(code.clone())).await;
    let theirs = found(&heard).expect("it's told what the account has");
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].nickname, w.s.ctx.db.known_user(&ash.uid).await.unwrap().unwrap().nickname);
    assert!(w.s.ctx.db.member(&new.uid).await.unwrap().is_none(), "nobody was here");
    let back = Backup::from_bytes(&theirs[0].backup).unwrap().open(&ash.code).unwrap();
    assert_eq!(back.uid(), ash.identity.uid());

    // The same trip to the browser is good for the identity that's back.
    let heard = w.knock(&back, PROTOCOL_VERSION, Some(code.clone())).await;
    let ServerMsg::Welcome { users, .. } = &heard[0] else { panic!("{heard:?}") };
    assert_eq!(users.iter().find(|u| u.uid == ash.uid).unwrap().roles, [ADMIN]);
    let now = state(&heard).unwrap();
    assert!(now.account.is_some() && now.backup.is_some());
    // Once.
    let again = w.knock(&new.identity, PROTOCOL_VERSION, Some(code)).await;
    assert!(matches!(rejection(&again), Some(RejectReason::SignInRequired { .. })), "{again:?}");
}

/// The identity that's back is still timed out, and where signing in is a must, nobody new gets in
/// with the account. Older apps are told in words.
#[tokio::test]
async fn an_account_brings_its_timeout_back_too() {
    let w = World::new(Settings { required: true, ..Default::default() }).await;
    let ctx = &w.s.ctx;
    let (ash, new) = (Person::new("ash"), Person::new("new"));
    drop(w.leaves_backup(&ash, json!({})).await);
    w.run_out(&ash.uid).await;
    ctx.db.set_timeout(&ash.uid, 7200, "calm down", None, now()).await.unwrap().unwrap();
    ctx.sync_timeouts(now()).await.unwrap();

    let code = w.code(&new.uid, json!({})).await;
    let heard = w.knock(&new.identity, PROTOCOL_VERSION, Some(code.clone())).await;
    let back = Backup::from_bytes(&found(&heard).unwrap()[0].backup).unwrap().open(&ash.code).unwrap();
    let heard = w.knock(&back, PROTOCOL_VERSION, Some(code)).await;
    assert!(heard.iter().any(|m| matches!(m, ServerMsg::TimedOut(Some(t)) if t.reason == "calm down")), "{heard:?}");

    // Without a copy to find, so it's as somebody new.
    sqlx::query("DELETE FROM identity_backups").execute(&ctx.db.pool).await.unwrap();
    let words =
        "Another identity with that account is timed out here for 2 hours. Use that one, or try again after that.";
    for version in [PROTOCOL_VERSION, timeouts::SINCE - 1] {
        let code = w.code(&new.uid, json!({})).await;
        let heard = w.knock(&new.identity, version, Some(code)).await;
        let why = rejection(&heard).unwrap_or_else(|| panic!("{heard:?}"));
        match why {
            RejectReason::AccountTimedOut { left_secs } if version == PROTOCOL_VERSION => {
                assert!((7190..=7200).contains(left_secs));
                assert_eq!(why.to_string(), words);
            }
            RejectReason::Banned { reason } if version < timeouts::SINCE => assert_eq!(reason, words),
            _ => panic!("{version}: {why:?}"),
        }
    }
    // Once it's over they may.
    ctx.db.lift_timeout(&ash.uid, None, now()).await.unwrap().unwrap();
    let code = w.code(&new.uid, json!({})).await;
    let heard = w.knock(&new.identity, PROTOCOL_VERSION, Some(code)).await;
    assert!(matches!(heard[0], ServerMsg::Welcome { .. }), "{heard:?}");
}

#[tokio::test]
async fn someone_who_would_rather_be_new_can_be() {
    let w = World::new(Settings::default()).await;
    let (ash, new) = (Person::new("ash"), Person::new("new"));
    let _ash = w.leaves_backup(&ash, json!({})).await;
    let mut device = Device::connect(&w.s.ctx, &new.uid, false).await;
    let code = w.code(&new.uid, json!({ "roles": ["admin"] })).await;
    let heard = w.hand_in(&mut device, &code, false).await;
    assert_eq!(found(&heard).unwrap().len(), 1);
    assert!(state(&heard).is_none(), "not signed in yet");
    assert_eq!(w.roles_of(&new.uid).await, NONE);
    let heard = w.hand_in(&mut device, &code, true).await;
    assert!(state(&heard).unwrap().account.is_some());
    assert_eq!(w.roles_of(&new.uid).await, [ADMIN]);
    // From then on it's one of the account's, and isn't asked again.
    device.send(ClientMsg::SignOut).await;
    let heard = w.signs_in(&mut device, &new.uid, json!({})).await;
    assert!(found(&heard).is_none() && state(&heard).unwrap().account.is_some());
}

#[tokio::test]
async fn a_code_isnt_good_for_other_peoples_identities() {
    let w = World::new(Settings::default()).await;
    let (ash, misty, new) = (Person::new("ash"), Person::new("misty"), Person::new("new"));
    let mut ash_pc = w.leaves_backup(&ash, json!({})).await;
    let mut misty_pc = w.leaves_backup(&misty, json!({ "sub": "sub-2" })).await;
    let code = w.code(&new.uid, json!({})).await;
    // Misty's account is another one, so hers isn't found, and she can't use the code.
    for as_new in [false, true] {
        assert_eq!(failure(&w.hand_in(&mut misty_pc, &code, as_new).await), Some(LINK_EXPIRED));
    }
    let mut device = Device::connect(&w.s.ctx, &new.uid, false).await;
    let heard = w.hand_in(&mut device, &code, false).await;
    let theirs = found(&heard).unwrap();
    assert_eq!(theirs.iter().map(|f| f.backup.as_slice()).collect::<Vec<_>>(), [ash.backup.as_bytes()]);
    // Ash's own, for which the account's owner asked on the new device.
    assert_eq!(failure(&w.hand_in(&mut ash_pc, &code, false).await), None);
    assert_eq!(failure(&w.hand_in(&mut device, &code, false).await), Some(LINK_EXPIRED), "once");
}

#[tokio::test]
async fn a_sealed_copy_outlasts_being_pruned_but_doesnt_get_past_a_ban() {
    let w = World::new(Settings::default()).await;
    let (ash, new) = (Person::new("ash"), Person::new("new"));
    drop(w.leaves_backup(&ash, json!({})).await);
    let gone = w.s.ctx.db.prune_members(std::slice::from_ref(&ash.uid), now() + 10).await.unwrap();
    assert_eq!(gone, [ash.uid.as_str()]);
    let code = w.code(&new.uid, json!({})).await;
    let heard = w.knock(&new.identity, PROTOCOL_VERSION, Some(code.clone())).await;
    assert!(matches!(heard[0], ServerMsg::Welcome { .. }), "signing in is up to them here");
    let theirs = found(&heard).unwrap();
    assert_eq!((theirs.len(), theirs[0].nickname.as_str()), (1, ""));
    let heard = w.knock(&ash.identity, PROTOCOL_VERSION, Some(code)).await;
    assert!(state(&heard).unwrap().account.is_some());

    w.s.ctx.db.ban(&ash.uid, "spam").await.unwrap();
    let code = w.code(&new.uid, json!({})).await;
    let heard = w.knock(&ash.identity, PROTOCOL_VERSION, Some(code.clone())).await;
    assert!(matches!(rejection(&heard), Some(RejectReason::Banned { .. })), "{heard:?}");
    let code = w.code(&new.uid, json!({})).await;
    let mut device = Device::connect(&w.s.ctx, &new.uid, false).await;
    assert!(failure(&w.hand_in(&mut device, &code, true).await).unwrap().contains("banned"), "nor as somebody new");
}
