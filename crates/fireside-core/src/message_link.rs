//! Links to a message:
//!
//! ```text
//! fireside://voice.example.com:7710/message/<channel id>/<message id>?fp=<sha256 hex>
//! ```
//!
//! They name the server like an [invite](crate::invite) does, but they aren't one: a link opens
//! only on a server you've already saved, and never adds, connects to or trusts one. Anybody can
//! write a link into a message, so everything in it is only a claim: the server decides whether
//! you may see the message. A link never carries a privilege key, and one that's there is ignored.
//!
//! `fp` is the server's certificate fingerprint. It says which server is meant however each
//! person reaches it (the app and the browser save different addresses for the same server).

use fireside_proto::{ChannelId, MessageId};

/// Longest link read. One has a host name of at most 253 bytes, two ids and a fingerprint.
pub const MAX_LINK_LEN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageLink {
    /// The server as [`crate::invite::Invite::address`] has it.
    pub address: String,
    /// The server's certificate fingerprint (lowercase hex SHA-256), if the link has it.
    pub fingerprint: Option<String>,
    pub channel: ChannelId,
    pub message: MessageId,
}

/// Which saved server a [`MessageLink`] is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    /// The one at this index.
    Known(usize),
    /// None of them.
    Unknown,
    /// The address is one you've saved, but the server there has a different certificate.
    Different,
}

impl MessageLink {
    /// The link's text, or `None` if the address can't be put in one.
    pub fn to_url(&self) -> Option<String> {
        let mut url = format!("fireside://{}/message/{}/{}", self.address, self.channel, self.message);
        if let Some(fp) = &self.fingerprint {
            url.push_str("?fp=");
            url.push_str(fp);
        }
        parse(&url).is_some().then_some(url)
    }

    /// Finds the link's server among the saved ones, given as (address, pinned fingerprint).
    ///
    /// The fingerprint settles it when both sides have one. Otherwise the address has to match.
    pub fn find<'a>(&self, saved: impl IntoIterator<Item = (&'a str, Option<&'a str>)>) -> Server {
        let mut found = Server::Unknown;
        for (i, (address, pinned)) in saved.into_iter().enumerate() {
            let same_address = address.eq_ignore_ascii_case(&self.address);
            match (&self.fingerprint, pinned) {
                (Some(fp), Some(pinned)) if fp.eq_ignore_ascii_case(pinned) => return Server::Known(i),
                (Some(_), Some(_)) if same_address && found == Server::Unknown => found = Server::Different,
                (Some(_), Some(_)) => {}
                _ if same_address && !matches!(found, Server::Known(_)) => found = Server::Known(i),
                _ => {}
            }
        }
        found
    }
}

/// Reads a link to a message, or `None` for anything else. Strict: a link is only ever one this
/// app would write.
pub fn parse(link: &str) -> Option<MessageLink> {
    let link = link.trim();
    let scheme = link.get(..11)?;
    if link.len() > MAX_LINK_LEN || !scheme.eq_ignore_ascii_case("fireside://") {
        return None;
    }
    let url = url::Url::parse(link).ok()?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return None;
    }
    let mut path = url.path_segments()?;
    let (Some("message"), Some(channel), Some(message), None) = (path.next(), path.next(), path.next(), path.next())
    else {
        return None;
    };
    // The same reading of the host, port and fingerprint as an invite.
    let invite = crate::invite::server(&url).ok()?;
    Some(MessageLink {
        address: invite.address,
        fingerprint: invite.fingerprint,
        channel: id(channel)?,
        message: id(message)?,
    })
}

/// A positive id in plain digits.
fn id(text: &str) -> Option<i64> {
    text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse().ok())?.filter(|id| *id > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "abababababababababababababababababababababababababababababababab";
    const OTHER: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

    fn link(address: &str, fingerprint: Option<&str>) -> MessageLink {
        MessageLink { address: address.into(), fingerprint: fingerprint.map(Into::into), channel: 3, message: 1234 }
    }

    #[test]
    fn links_round_trip() {
        for address in ["chat.example.com", "chat.example.com:7710", "192.168.1.20:7710", "[::1]:7710"] {
            for fp in [Some(FP), None] {
                let link = link(address, fp);
                assert_eq!(parse(&link.to_url().unwrap()), Some(link));
            }
        }
        assert_eq!(
            link("a.example:1", Some(FP)).to_url().unwrap(),
            format!("fireside://a.example:1/message/3/1234?fp={FP}")
        );
        // An address that would make it some other link.
        assert_eq!(link("a.example/x", None).to_url(), None);
        assert_eq!(link("", None).to_url(), None);
    }

    #[test]
    fn anything_else_isnt_one() {
        for odd in [
            "",
            "fireside://",
            "fireside:///message/1/2",
            "fireside://a.example",
            "fireside://a.example/message/1",
            "fireside://a.example/message/1/2/3",
            "fireside://a.example/message/1/2/",
            "fireside://a.example/message/0/2",
            "fireside://a.example/message/-1/2",
            "fireside://a.example/message/+1/2",
            "fireside://a.example/message/1/99999999999999999999",
            "fireside://a.example/message//2",
            "fireside://a.example/Message/1/2",
            "fireside://a.example/message/1/2?fp=nothex",
            "fireside://a.example/message/1/2#x",
            "fireside://me@a.example/message/1/2",
            "fireside://me:pw@a.example/message/1/2",
            "https://a.example/message/1/2",
            "javascript:alert(1)//message/1/2",
            "a.example/message/1/2",
            "🔥🔥🔥🔥",
        ] {
            assert_eq!(parse(odd), None, "{odd}");
        }
        assert_eq!(parse(&format!("fireside://{}/message/1/2", "a".repeat(MAX_LINK_LEN))), None);
        // A key in a link is never read; one is only ever redeemed from an invite.
        let with_key = parse("fireside://a.example/message/3/1234?key=secret").unwrap();
        assert_eq!(with_key, link("a.example", None));
    }

    #[test]
    fn a_link_isnt_an_invite() {
        assert!(crate::invite::parse("fireside://a.example/message/3/1234").is_err());
        assert!(crate::invite::parse(&link("a.example", Some(FP)).to_url().unwrap()).is_err());
    }

    #[test]
    fn the_fingerprint_says_which_server() {
        let saved = [("one.example", Some(OTHER)), ("two.example:7710", Some(FP)), ("new.example", None)];
        let find = |address, fp| link(address, fp).find(saved);
        assert_eq!(find("two.example:7710", Some(FP)), Server::Known(1));
        // Reached at another address, it's still that server.
        assert_eq!(find("site.example", Some(FP)), Server::Known(1));
        assert_eq!(find("one.example", Some(FP)), Server::Known(1));
        // Someone else's certificate at an address you've saved.
        let unseen = "ef".repeat(32);
        assert_eq!(find("one.example", Some(&unseen)), Server::Different);
        assert_eq!(find("nowhere.example", Some(&unseen)), Server::Unknown);
        // Without a fingerprint on one side, the address has to do.
        assert_eq!(find("ONE.example", None), Server::Known(0));
        assert_eq!(find("new.example", Some(&unseen)), Server::Known(2));
        assert_eq!(find("nowhere.example", None), Server::Unknown);
    }
}
