//! Invite links and plain addresses.
//!
//! ```text
//! fireside://voice.example.com:7710?fp=<sha256 hex>&key=<privilege key>
//! voice.example.com            (SRV lookup, then the default port; trust on first use)
//! 192.168.1.20:7710
//! ```
//!
//! A domain name without a port is kept bare so the connection can look up
//! `_fireside._udp.<host>` SRV records first (see `conn::resolve`).

use fireside_proto::DEFAULT_PORT;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    /// `host:port`, or a bare domain name when the input had no port (resolved via SRV, then
    /// the default port).
    pub address: String,
    /// Pinned certificate fingerprint (lowercase hex SHA-256). `None` means trust on first use.
    pub fingerprint: Option<String>,
    /// One-time privilege key to redeem on connect.
    pub privilege_key: Option<String>,
}

pub fn parse(input: &str) -> Result<Invite, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("enter an address or invite link".into());
    }
    let with_scheme = if input.contains("://") { input.to_owned() } else { format!("fireside://{input}") };
    let url = url::Url::parse(&with_scheme).map_err(|e| format!("not a valid address: {e}"))?;
    if url.scheme() != "fireside" {
        return Err(format!("unsupported link type '{}://'", url.scheme()));
    }
    if crate::message_link::parse(input).is_some() {
        return Err("that's a link to a message, not an invite; ask whoever sent it for an invite link".into());
    }
    server(&url)
}

/// The server a `fireside://` URL names, whatever its path.
pub(crate) fn server(url: &url::Url) -> Result<Invite, String> {
    let host = url.host_str().filter(|h| !h.is_empty()).ok_or("the address has no host")?;
    // Non-special URL schemes don't parse IPv4 hosts, so check for IP literals by hand.
    let is_ip = host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok();
    let address = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None if is_ip => format!("{host}:{DEFAULT_PORT}"),
        None => host.to_owned(),
    };

    let mut fingerprint = None;
    let mut privilege_key = None;
    for (k, v) in url.query_pairs() {
        match &*k {
            "fp" => {
                let fp = v.trim().to_ascii_lowercase();
                if fp.len() != 64 || !fp.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err("the invite's certificate fingerprint is malformed".into());
                }
                fingerprint = Some(fp);
            }
            "key" if !v.trim().is_empty() => privilege_key = Some(v.trim().to_owned()),
            _ => {}
        }
    }
    Ok(Invite { address, fingerprint, privilege_key })
}

/// The URL of `/api/info` on a server's site (see the server's `[web]` settings), which says
/// how browsers connect and carries the invite link. `address` is the site's host, with a port
/// if it has one, or its URL. Plain HTTP only for this machine, which is all browsers allow.
pub fn site_info_url(address: &str) -> String {
    let address = address.trim().trim_end_matches('/');
    if address.starts_with("https://") || address.starts_with("http://") {
        return format!("{address}/api/info");
    }
    let host = match address.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => address.split(':').next().unwrap_or_default(),
    };
    let scheme = if matches!(host, "localhost" | "127.0.0.1" | "::1") { "http" } else { "https" };
    format!("{scheme}://{address}/api/info")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_info_urls() {
        assert_eq!(site_info_url("chat.example.com"), "https://chat.example.com/api/info");
        assert_eq!(site_info_url("chat.example.com:8443/"), "https://chat.example.com:8443/api/info");
        assert_eq!(site_info_url("https://chat.example.com/"), "https://chat.example.com/api/info");
        assert_eq!(site_info_url("localhost:7780"), "http://localhost:7780/api/info");
        assert_eq!(site_info_url("[::1]:7780"), "http://[::1]:7780/api/info");
    }

    #[test]
    fn domains_without_a_port_stay_bare_for_srv() {
        let invite = parse("example.com").unwrap();
        assert_eq!(invite.address, "example.com");
        assert_eq!(invite.fingerprint, None);
        assert_eq!(parse("example.com:7710").unwrap().address, "example.com:7710");
    }

    #[test]
    fn ip_literals_get_the_default_port() {
        assert_eq!(parse("192.168.1.20").unwrap().address, format!("192.168.1.20:{DEFAULT_PORT}"));
        assert_eq!(parse("[::1]").unwrap().address, format!("[::1]:{DEFAULT_PORT}"));
    }

    #[test]
    fn invite_links_carry_fingerprint_and_key() {
        let fp = "ab".repeat(32);
        let invite = parse(&format!("fireside://10.0.0.2:9000?fp={fp}&key=tok")).unwrap();
        assert_eq!(invite.address, "10.0.0.2:9000");
        assert_eq!(invite.fingerprint.as_deref(), Some(fp.as_str()));
        assert_eq!(invite.privilege_key.as_deref(), Some("tok"));
    }

    #[test]
    fn ipv6_and_bad_input() {
        assert_eq!(parse("[::1]:7000").unwrap().address, "[::1]:7000");
        assert!(parse("https://example.com").is_err());
        assert!(parse("fireside://h?fp=nothex").is_err());
        assert!(parse("  ").is_err());
    }
}
