//! Invite links and plain addresses.
//!
//! ```text
//! fireside://voice.example.com:7710?fp=<sha256 hex>&key=<privilege key>
//! voice.example.com            (default port, trust on first use)
//! 192.168.1.20:7710
//! ```

use fireside_proto::DEFAULT_PORT;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    /// `host:port`, ready for DNS lookup.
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
    let host = url.host_str().filter(|h| !h.is_empty()).ok_or("the address has no host")?;
    let port = url.port().unwrap_or(DEFAULT_PORT);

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
    Ok(Invite { address: format!("{host}:{port}"), fingerprint, privilege_key })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_hosts_get_the_default_port() {
        let invite = parse("example.com").unwrap();
        assert_eq!(invite.address, format!("example.com:{DEFAULT_PORT}"));
        assert_eq!(invite.fingerprint, None);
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
