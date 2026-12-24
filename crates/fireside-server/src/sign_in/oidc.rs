//! Talking to the provider: discovery, where to send the browser, and turning what it comes back
//! with into a checked [`Account`]. The protocol is the `openidconnect` crate's; this holds the
//! settings, the HTTP it runs over, and the few checks it leaves to its caller.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use bytes::Bytes;
use http::header::{HOST, HeaderValue, USER_AGENT};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use openidconnect::core::{
    CoreAuthDisplay, CoreAuthPrompt, CoreAuthenticationFlow, CoreClaimName, CoreClaimType, CoreClientAuthMethod,
    CoreErrorResponseType, CoreGenderClaim, CoreGrantType, CoreJsonWebKey, CoreJweContentEncryptionAlgorithm,
    CoreJweKeyManagementAlgorithm, CoreJwsSigningAlgorithm, CoreResponseMode, CoreResponseType, CoreRevocableToken,
    CoreRevocationErrorResponse, CoreSubjectIdentifierType, CoreTokenIntrospectionResponse, CoreTokenType,
};
use openidconnect::{
    AccessTokenHash, AdditionalClaims, AdditionalProviderMetadata, AuthorizationCode, ClaimsVerificationError, Client,
    ClientId, ClientSecret, CsrfToken, EmptyExtraTokenFields, EndSessionUrl, EndpointMaybeSet, EndpointNotSet,
    EndpointSet, HttpRequest, HttpResponse, IdToken, IdTokenFields, IdTokenVerifier, IssuerUrl, LogoutRequest, Nonce,
    OAuth2TokenResponse, PkceCodeChallenge, PkceCodeVerifier, PostLogoutRedirectUrl, ProviderMetadata, RedirectUrl,
    Scope, SignatureVerificationError, StandardErrorResponse, StandardTokenResponse, TokenResponse,
};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

/// `openid` is added by the library. The provider leaves out what it isn't asked for.
const SCOPES: [&str; 4] = ["profile", "email", "roles", "groups"];
/// The provider's role for its administrators.
const ADMIN: &str = "admin";
/// How long one request to the provider may take in all.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Largest answer read from the provider.
const MAX_ANSWER: usize = 1 << 20;
/// How long discovery and the provider's keys are kept, unless a token turns up that they don't fit.
const KEEP: Duration = Duration::from_secs(5 * 60);
/// How long until a provider that couldn't be reached is asked again. Whoever comes in between
/// hears it at once, not after everyone before them has waited it out.
const RETRY: Duration = Duration::from_secs(5);

/// Claims beyond the standard ones.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Extra {
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub groups: Vec<String>,
}

impl AdditionalClaims for Extra {}

/// Discovery fields beyond the standard ones.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtraMetadata {
    end_session_endpoint: Option<EndSessionUrl>,
    /// It says who it is when it sends the browser back (RFC 9207), so an answer that doesn't is
    /// somebody else's.
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

impl AdditionalProviderMetadata for ExtraMetadata {}

type Metadata = ProviderMetadata<
    ExtraMetadata,
    CoreAuthDisplay,
    CoreClientAuthMethod,
    CoreClaimName,
    CoreClaimType,
    CoreGrantType,
    CoreJweContentEncryptionAlgorithm,
    CoreJweKeyManagementAlgorithm,
    CoreJsonWebKey,
    CoreResponseMode,
    CoreResponseType,
    CoreSubjectIdentifierType,
>;

pub type Token = IdToken<Extra, CoreGenderClaim, CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm>;

type Tokens = StandardTokenResponse<
    IdTokenFields<
        Extra,
        EmptyExtraTokenFields,
        CoreGenderClaim,
        CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm,
    >,
    CoreTokenType,
>;

type OidcClient = Client<
    Extra,
    CoreAuthDisplay,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJsonWebKey,
    CoreAuthPrompt,
    StandardErrorResponse<CoreErrorResponseType>,
    Tokens,
    CoreTokenIntrospectionResponse,
    CoreRevocableToken,
    CoreRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

/// Who signed in, as the provider's signed ID token says.
#[derive(Clone, PartialEq, Eq)]
pub struct Account {
    /// Stays the same whatever else changes. Never go by the email address.
    pub sub: String,
    /// What they're called there. May be empty.
    pub name: String,
    pub admin: bool,
    pub groups: Vec<String>,
    /// To sign out with.
    pub id_token: String,
}

/// Without the ID token, which is good for signing them out.
impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { sub, name, admin, groups, id_token: _ } = self;
        let mut out = f.debug_struct("Account");
        out.field("sub", sub).field("name", name).field("admin", admin).field("groups", groups).finish_non_exhaustive()
    }
}

/// What has to be remembered between sending the browser off and its return.
#[derive(Debug)]
pub struct Attempt {
    pub state: CsrfToken,
    nonce: Nonce,
    verifier: PkceCodeVerifier,
}

pub struct Provider {
    issuer: IssuerUrl,
    client_id: ClientId,
    client_secret: ClientSecret,
    redirect: RedirectUrl,
    signed_out: PostLogoutRedirectUrl,
    tls: Arc<ClientConfig>,
    published: tokio::sync::Mutex<Published>,
}

/// What came of asking the provider about itself, and when it was asked.
#[derive(Default)]
struct Published {
    metadata: Option<(Instant, Metadata)>,
    failed: Option<(Instant, String)>,
}

impl Provider {
    /// `site` is the origin of the server's own site, without a slash at the end.
    pub fn new(issuer: &str, client_id: String, client_secret: String, site: &str) -> anyhow::Result<Self> {
        let issuer = IssuerUrl::new(issuer.trim().to_owned()).context("the issuer isn't a URL")?;
        ensure!(is_safe(issuer.url()), "the issuer has to start with https://");
        Ok(Self {
            issuer,
            client_id: ClientId::new(client_id),
            client_secret: ClientSecret::new(client_secret),
            redirect: RedirectUrl::new(format!("{site}{}", super::pages::CALLBACK))?,
            signed_out: PostLogoutRedirectUrl::new(format!("{site}{}", super::pages::SIGNED_OUT))?,
            tls: crate::integrations::request::tls(crate::integrations::request::public_roots()),
            published: Default::default(),
        })
    }

    pub fn issuer(&self) -> &str {
        self.issuer.as_str()
    }

    pub fn redirect(&self) -> &str {
        self.redirect.as_str()
    }

    /// What the provider publishes about itself, with its keys.
    async fn metadata(&self) -> anyhow::Result<Metadata> {
        self.metadata_since(None).await
    }

    /// The same, asked for after `since`.
    async fn metadata_since(&self, since: Option<Instant>) -> anyhow::Result<Metadata> {
        // Held while fetching, so a crowd arriving at once asks once.
        let mut kept = self.published.lock().await;
        let good = |at: &Instant| at.elapsed() < KEEP && since.is_none_or(|since| *at > since);
        if let Some((_, metadata)) = kept.metadata.as_ref().filter(|(at, _)| good(at)) {
            return Ok(metadata.clone());
        }
        if let Some((_, why)) = kept.failed.as_ref().filter(|(at, _)| at.elapsed() < RETRY) {
            bail!("{why} (a moment ago)");
        }
        let http = |request| fetch(self.tls.clone(), request);
        let asked = Instant::now();
        // This checks that it's about the issuer it was asked for.
        match Metadata::discover_async(self.issuer.clone(), &http).await.map_err(explain) {
            Ok(metadata) => {
                *kept = Published { metadata: Some((asked, metadata.clone())), failed: None };
                Ok(metadata)
            }
            Err(e) => {
                kept.failed = Some((Instant::now(), format!("{e:#}")));
                Err(e)
            }
        }
    }

    fn client(&self, metadata: Metadata) -> OidcClient {
        OidcClient::from_provider_metadata(metadata, self.client_id.clone(), Some(self.client_secret.clone()))
            .set_redirect_uri(self.redirect.clone())
    }

    /// Where to send the browser to sign in, and what to check it against when it's back.
    pub async fn begin(&self) -> anyhow::Result<(Url, Attempt)> {
        let client = self.client(self.metadata().await?);
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, state, nonce) = client
            .authorize_url(CoreAuthenticationFlow::AuthorizationCode, CsrfToken::new_random, Nonce::new_random)
            .add_scopes(SCOPES.map(|s| Scope::new(s.to_owned())))
            .set_pkce_challenge(challenge)
            .url();
        Ok((url, Attempt { state, nonce, verifier }))
    }

    /// Fails unless an answer that says it's from `iss` can be this provider's.
    pub async fn check_sender(&self, iss: Option<&str>) -> anyhow::Result<()> {
        match iss {
            Some(iss) => ensure!(iss == self.issuer(), "the answer is from another provider"),
            None => {
                let says = self.metadata().await?.additional_metadata().authorization_response_iss_parameter_supported;
                ensure!(!says, "the answer doesn't say which provider it's from");
            }
        }
        Ok(())
    }

    /// Exchanges the code the browser came back with, and checks the ID token: its signature
    /// against the provider's published keys, issuer, audience, expiry and nonce.
    pub async fn finish(&self, code: String, attempt: Attempt) -> anyhow::Result<Account> {
        let mut client = self.client(self.metadata().await?);
        let http = |request| fetch(self.tls.clone(), request);
        let tokens = client
            .exchange_code(AuthorizationCode::new(code))?
            .set_pkce_verifier(attempt.verifier)
            .request_async(&http)
            .await
            .map_err(explain)?;
        let token = tokens.id_token().context("the provider sent no ID token")?;
        let received = Instant::now();
        let mut claims = token.claims(&verifier(&client), &attempt.nonce);
        // It may be signed with a key that's newer than the ones we have.
        if let Err(ClaimsVerificationError::SignatureVerification(
            SignatureVerificationError::NoMatchingKey | SignatureVerificationError::CryptoError(_),
        )) = claims
        {
            client = self.client(self.metadata_since(Some(received)).await?);
            claims = token.claims(&verifier(&client), &attempt.nonce);
        }
        let claims = claims.map_err(|e| explain(e).context("bad ID token"))?;
        // The library leaves these two to us.
        if let Some(party) = claims.authorized_party() {
            ensure!(*party == self.client_id, "the ID token was made for another app");
        }
        if let Some(expected) = claims.access_token_hash() {
            let hash = AccessTokenHash::from_token(
                tokens.access_token(),
                token.signing_alg()?,
                token.signing_key(&verifier(&client))?,
            )?;
            ensure!(hash == *expected, "the access token isn't the ID token's");
        }
        let extra = claims.additional_claims();
        let name = claims.name().and_then(|n| n.get(None)).map(|n| n.trim().to_owned()).unwrap_or_default();
        Ok(Account {
            sub: claims.subject().to_string(),
            name: name.chars().filter(|c| !c.is_control()).take(64).collect(),
            admin: extra.roles.iter().any(|r| r == ADMIN),
            groups: extra.groups.clone(),
            id_token: token.to_string(),
        })
    }

    /// Where to send the browser to sign out at the provider too, if it has such a page.
    pub async fn sign_out_url(&self, id_token: &str) -> anyhow::Result<Option<Url>> {
        let Some(endpoint) = self.metadata().await?.additional_metadata().end_session_endpoint.clone() else {
            return Ok(None);
        };
        let token: Token = id_token.parse().map_err(|e| anyhow!("the stored ID token doesn't parse: {e}"))?;
        let request = LogoutRequest::from(endpoint)
            .set_id_token_hint(&token)
            .set_client_id(self.client_id.clone())
            .set_post_logout_redirect_uri(self.signed_out.clone());
        Ok(Some(request.http_get_url()))
    }
}

/// Takes only the provider's own keys: the library would take the client secret as one too.
fn verifier(client: &OidcClient) -> IdTokenVerifier<'_, CoreJsonWebKey> {
    client.id_token_verifier().set_allowed_algs([CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256])
}

/// An error with what caused it. The library's own messages stop at the first.
fn explain(e: impl std::error::Error) -> anyhow::Error {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(e) = cause {
        text = format!("{text}: {e}");
        cause = e.source();
    }
    anyhow!(text)
}

/// Encrypted, or never leaves this machine.
pub fn is_safe(url: &Url) -> bool {
    let local = match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    url.scheme() == "https" || (url.scheme() == "http" && local)
}

#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct HttpError(anyhow::Error);

/// One request to the provider. Redirects aren't followed.
async fn fetch(tls: Arc<ClientConfig>, request: HttpRequest) -> Result<HttpResponse, HttpError> {
    let host = request.uri().host().unwrap_or_default().to_owned();
    match tokio::time::timeout(TIMEOUT, exchange(tls, request)).await {
        Ok(answer) => answer.map_err(|e| HttpError(e.context(format!("asking {host}")))),
        Err(_) => Err(HttpError(anyhow!("asking {host}: timed out"))),
    }
}

async fn exchange(tls: Arc<ClientConfig>, request: HttpRequest) -> anyhow::Result<HttpResponse> {
    let url = Url::parse(&request.uri().to_string())?;
    // The secret goes with these. Discovery says where, so it's checked here and not only there.
    ensure!(is_safe(&url), "{} isn't an https:// address", url.origin().ascii_serialization());
    let host = url.host_str().context("no host")?.trim_matches(['[', ']']).to_owned();
    let port = url.port_or_known_default().context("no port")?;
    let tcp = TcpStream::connect((host.as_str(), port)).await?;

    let (mut parts, body) = request.into_parts();
    parts.uri = url[url::Position::BeforePath..url::Position::AfterQuery].parse()?;
    let authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
    parts.headers.insert(HOST, HeaderValue::from_str(authority)?);
    parts.headers.insert(USER_AGENT, HeaderValue::from_static("Fireside"));
    let request = http::Request::from_parts(parts, Full::new(Bytes::from(body)));
    if url.scheme() == "http" {
        return talk(tcp, request).await;
    }
    let stream = TlsConnector::from(tls).connect(ServerName::try_from(host)?, tcp).await?;
    talk(stream, request).await
}

async fn talk(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    request: http::Request<Full<Bytes>>,
) -> anyhow::Result<HttpResponse> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    // Closed when this returns, or is given up on.
    let mut driver = tokio::task::JoinSet::new();
    driver.spawn(connection);
    let (parts, body) = sender.send_request(request).await?.into_parts();
    let body = match Limited::new(body, MAX_ANSWER).collect().await {
        Ok(body) => body.to_bytes().to_vec(),
        Err(e) => bail!("reading the answer: {e}"),
    };
    Ok(HttpResponse::from_parts(parts, body))
}
