//! Requests to apps' endpoints. Whoever sets up an app picks the address, so this keeps them from
//! reaching anything the server can and they can't: the addresses a name leads to are checked, and
//! one of those is connected to, not the name again. Redirects aren't followed, and there are
//! limits on how long an answer may take and how big it may be.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fireside_proto::integration::MAX_ENDPOINT;
use http::header::{CONTENT_TYPE, HOST, USER_AGENT};
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use url::{Host, Url};

/// Largest answer read.
const MAX_ANSWER: usize = 16 * 1024;
/// How long one address gets to pick up before the next is tried.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// What came back.
pub struct Answer {
    pub status: StatusCode,
    pub body: Bytes,
}

/// Why nothing did.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The endpoint leads only to addresses the server won't call.
    NotPublic,
    Unreachable,
    TooBig,
}

impl Failure {
    pub fn why(&self) -> &'static str {
        match self {
            Self::NotPublic => "its address isn't on the public internet, so the server won't call it",
            Self::Unreachable => "it can't be reached",
            Self::TooBig => "its answer is too big",
        }
    }
}

/// HTTPS against the usual public certificate authorities.
pub fn tls(roots: RootCertStore) -> Arc<ClientConfig> {
    let config = ClientConfig::builder_with_provider(crate::tls::provider())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions");
    let mut config = config.with_root_certificates(roots).with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

pub fn public_roots() -> RootCertStore {
    webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect()
}

/// True for an address anyone on the internet could reach. Everything set aside for something else
/// is refused, along with the ranges that carry an IPv4 address inside an IPv6 one.
fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(matches!(a, 0 | 10 | 127 | 224..)
                || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
                || (a, b) == (169, 254)
                || (a == 172 && (16..32).contains(&b))
                || (a, b, c) == (192, 0, 0)
                || (a, b, c) == (192, 0, 2)
                || (a, b, c) == (192, 88, 99)
                || (a, b) == (192, 168)
                || (a == 198 && (18..20).contains(&b))
                || (a, b, c) == (198, 51, 100)
                || (a, b, c) == (203, 0, 113))
        }
        IpAddr::V6(ip) => {
            let within = |net: Ipv6Addr, bits: u32| (ip.to_bits() ^ net.to_bits()) >> (128 - bits) == 0;
            let net = |a, b| Ipv6Addr::new(a, b, 0, 0, 0, 0, 0, 0);
            within(net(0x2000, 0), 3)
                && !within(net(0x2001, 0), 23)
                && !within(net(0x2001, 0xdb8), 32)
                && !within(net(0x2002, 0), 16)
                && !within(net(0x3fff, 0), 20)
        }
    }
}

/// May the server connect to `address`? Without encryption, only where the operator said so.
fn may_connect(address: SocketAddr, https: bool, allow: &[SocketAddr]) -> bool {
    // `::ffff:127.0.0.1` is `127.0.0.1`, whichever way either was written.
    let canonical = |a: SocketAddr| SocketAddr::new(a.ip().to_canonical(), a.port());
    let address = canonical(address);
    allow.iter().any(|a| canonical(*a) == address) || (https && is_public(address.ip()))
}

/// Checks and tidies the endpoint someone typed. A name's addresses are only checked when it's
/// called, since they can change.
pub fn check_endpoint(raw: &str, allow: &[SocketAddr]) -> Result<String, String> {
    let raw = raw.trim();
    let bad = || "the endpoint has to be an address like https://bot.example.com/fireside".to_owned();
    if raw.len() > MAX_ENDPOINT {
        return Err(format!("the endpoint is over {MAX_ENDPOINT} characters"));
    }
    let url = Url::parse(raw).map_err(|_| bad())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(bad());
    }
    let https = url.scheme() == "https";
    let port = url.port_or_known_default().ok_or_else(bad)?;
    let literal = match url.host().ok_or_else(bad)? {
        Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        Host::Domain(_) => None,
    };
    let refused = match literal {
        Some(ip) => !may_connect(SocketAddr::new(ip, port), https, allow),
        None => !https && allow.is_empty(),
    };
    if refused && !https {
        return Err("the endpoint has to start with https://".into());
    }
    if refused {
        return Err("the endpoint's address isn't on the public internet".into());
    }
    Ok(url.into())
}

/// POSTs `body` to `endpoint`. The caller puts a limit on how long it takes in all.
pub async fn send(
    tls: &Arc<ClientConfig>,
    endpoint: &str,
    allow: &[SocketAddr],
    headers: &[(&str, String)],
    body: Vec<u8>,
) -> Result<Answer, Failure> {
    let url = Url::parse(endpoint).map_err(|_| Failure::Unreachable)?;
    let https = url.scheme() == "https";
    let port = url.port_or_known_default().ok_or(Failure::Unreachable)?;
    let host = url.host().ok_or(Failure::Unreachable)?;
    let addresses: Vec<SocketAddr> = match &host {
        Host::Ipv4(ip) => vec![SocketAddr::new(IpAddr::V4(*ip), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(IpAddr::V6(*ip), port)],
        Host::Domain(name) => {
            let found = tokio::net::lookup_host((*name, port)).await;
            found.map_err(|_| Failure::Unreachable)?.collect()
        }
    };
    if addresses.is_empty() {
        return Err(Failure::Unreachable);
    }
    let allowed: Vec<SocketAddr> = addresses.into_iter().filter(|a| may_connect(*a, https, allow)).collect();
    if allowed.is_empty() {
        return Err(Failure::NotPublic);
    }
    let mut tcp = None;
    for address in allowed {
        if let Ok(Ok(stream)) = timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
            tcp = Some(stream);
            break;
        }
    }
    let tcp = tcp.ok_or(Failure::Unreachable)?;

    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let mut request = Request::post(path)
        .header(HOST, authority)
        .header(USER_AGENT, "Fireside")
        .header(CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let request = request.body(Full::new(Bytes::from(body))).map_err(|_| Failure::Unreachable)?;
    if !https {
        return exchange(tcp, request).await;
    }
    let name = match host {
        Host::Domain(name) => ServerName::try_from(name.to_owned()).map_err(|_| Failure::Unreachable)?,
        Host::Ipv4(ip) => ServerName::from(IpAddr::V4(ip)),
        Host::Ipv6(ip) => ServerName::from(IpAddr::V6(ip)),
    };
    let stream = TlsConnector::from(tls.clone()).connect(name, tcp).await.map_err(|_| Failure::Unreachable)?;
    exchange(stream, request).await
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    request: Request<Full<Bytes>>,
) -> Result<Answer, Failure> {
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(MAX_ANSWER)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_| Failure::Unreachable)?;
    // Closed when this returns, or is given up on.
    let mut driver = JoinSet::new();
    driver.spawn(connection);
    let answer = sender.send_request(request).await.map_err(|_| Failure::Unreachable)?;
    let status = answer.status();
    let body = Limited::new(answer.into_body(), MAX_ANSWER).collect().await;
    let body = body
        .map_err(|e| if e.is::<http_body_util::LengthLimitError>() { Failure::TooBig } else { Failure::Unreachable })?;
    Ok(Answer { status, body: body.to_bytes() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_public() {
        for ip in ["1.1.1.1", "93.184.215.14", "172.15.0.1", "172.32.0.1", "100.63.0.1", "2606:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "127.8.8.8",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.168.1.1",
            "198.18.0.1",
            "203.0.113.7",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::7f00:1",
            "64:ff9b::7f00:1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn endpoints_are_checked_when_they_are_saved() {
        let none: &[SocketAddr] = &[];
        let ok = check_endpoint(" https://Bot.example.com/fireside?x=1 ", none);
        assert_eq!(ok.as_deref(), Ok("https://bot.example.com/fireside?x=1"));
        for bad in [
            "",
            "bot.example.com",
            "ftp://bot.example.com",
            "http://bot.example.com",
            "https://user:pass@bot.example.com",
            "https://bot.example.com/#x",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://[::ffff:10.0.0.1]/",
            // Other ways to write 127.0.0.1.
            "https://2130706433/",
            "https://0x7f.1/",
            "https://169.254.169.254/latest/meta-data",
        ] {
            assert!(check_endpoint(bad, none).is_err(), "{bad}");
        }
        assert!(check_endpoint(&format!("https://bot.example.com/{}", "x".repeat(MAX_ENDPOINT)), none).is_err());

        // What the operator allowed, on that port only.
        let allow = ["127.0.0.1:9000".parse().unwrap()];
        assert!(check_endpoint("http://127.0.0.1:9000/", &allow).is_ok());
        assert!(check_endpoint("http://127.0.0.1:9001/", &allow).is_err());
        assert!(check_endpoint("http://127.0.0.2:9000/", &allow).is_err());
        assert!(check_endpoint("http://1.1.1.1/", &allow).is_err(), "never unencrypted to the internet");
        // Written as IPv6, on either side, it's the same address.
        let mapped = ["[::ffff:127.0.0.1]:9000".parse().unwrap()];
        for (allow, port, ok) in [(&allow, 9000, true), (&mapped, 9000, true), (&mapped, 9001, false)] {
            for host in ["127.0.0.1", "[::ffff:127.0.0.1]"] {
                assert_eq!(check_endpoint(&format!("http://{host}:{port}/"), allow).is_ok(), ok, "{host}:{port}");
            }
        }
    }
}
