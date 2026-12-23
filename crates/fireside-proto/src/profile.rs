//! Profile details beyond the nickname and avatar: a short bio, a few links and an accent colour
//! for the profile card. They travel with the identity like the nickname does, so they only
//! reach servers you connect to.
//!
//! Both ends clean them with [`clean_profile`]: the client before sending, the server before
//! storing and redistributing. Links are plain `http(s)` URLs, ASCII only, with no user info, so
//! the host the card shows is the host a browser opens.

use serde::{Deserialize, Serialize};

/// Longest bio, in characters.
pub const MAX_BIO_CHARS: usize = 300;
/// Most lines a bio can have.
pub const MAX_BIO_LINES: usize = 8;
/// Most links on a profile.
pub const MAX_LINKS: usize = 5;
/// Longest link label, in characters.
pub const MAX_LINK_LABEL_CHARS: usize = 32;
/// Longest link URL, in bytes (URLs are ASCII).
pub const MAX_LINK_URL_LEN: usize = 256;

/// The extra profile fields carried in [`crate::UserInfo`], [`crate::ClientMsg::Hello`] and
/// [`crate::ClientMsg::SetProfile`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(default)]
pub struct UserProfile {
    /// Plain text, at most [`MAX_BIO_CHARS`] characters and [`MAX_BIO_LINES`] lines.
    pub bio: String,
    /// Accent colour for the card's banner, as RGB.
    pub banner: Option<[u8; 3]>,
    /// At most [`MAX_LINKS`].
    pub links: Vec<ProfileLink>,
}

impl UserProfile {
    pub fn is_empty(&self) -> bool {
        self.bio.is_empty() && self.links.is_empty() && self.banner.is_none()
    }
}

/// What a server remembers about an identity that has connected before, online or not. The
/// answer to [`crate::ClientMsg::FetchUser`], so chat authors who've left can still be looked up.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct KnownUser {
    pub uid: String,
    /// The nickname they last used here.
    pub nickname: String,
    pub avatar: Option<crate::ImageHash>,
    /// The roles they hold here, not counting `@everyone`.
    pub roles: Vec<crate::RoleId>,
    /// Security level when they last connected.
    pub security_level: u8,
    pub profile: UserProfile,
    /// Unix seconds of their last connection.
    pub last_seen: i64,
}

/// A labelled web link on a profile.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ProfileLink {
    /// Shown instead of the URL. May be empty, in which case clients show the host.
    pub label: String,
    /// An `http://` or `https://` URL accepted by [`link_host`].
    pub url: String,
}

impl ProfileLink {
    /// The host the link goes to, lowercased. `None` if the URL isn't valid.
    pub fn host(&self) -> Option<String> {
        link_host(&self.url).map(str::to_ascii_lowercase)
    }
}

/// Why a profile was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileError {
    BioTooLong,
    BioInvalid,
    TooManyLinks,
    /// The link at this index (0-based) is invalid.
    Link(usize, LinkError),
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BioTooLong => {
                write!(f, "bio is longer than {MAX_BIO_CHARS} characters or {MAX_BIO_LINES} lines")
            }
            Self::BioInvalid => f.write_str("bio contains control characters"),
            Self::TooManyLinks => write!(f, "a profile can have at most {MAX_LINKS} links"),
            Self::Link(i, why) => write!(f, "link {}: {why}", i + 1),
        }
    }
}

impl std::error::Error for ProfileError {}

/// Why a link was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    /// The label is too long or contains control characters.
    Label,
    /// The URL doesn't start with `http://` or `https://`.
    Scheme,
    TooLong,
    /// Not a URL this protocol accepts: spaces, non-ASCII, user info, or a bad host or port.
    Url,
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Label => write!(f, "labels are up to {MAX_LINK_LABEL_CHARS} characters on one line"),
            Self::Scheme => f.write_str("links must start with https:// or http://"),
            Self::TooLong => write!(f, "links are at most {MAX_LINK_URL_LEN} characters"),
            Self::Url => f.write_str("that isn't a valid web address"),
        }
    }
}

impl std::error::Error for LinkError {}

/// Unicode bidirectional embedding, override and isolate controls. They aren't `is_control`, but
/// they can make text read differently from how it's stored, so profiles refuse them.
pub(crate) fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Normalises line endings, trims, and checks a bio. Newlines are allowed (runs of blank lines
/// collapse to one); other control characters are refused. An empty bio is fine.
pub fn clean_bio(raw: &str) -> Result<String, ProfileError> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    if text.chars().any(|c| (c.is_control() && c != '\n') || is_bidi_control(c)) {
        return Err(ProfileError::BioInvalid);
    }
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0;
    for line in text.trim().lines().map(str::trim_end) {
        if line.is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if out.chars().count() > MAX_BIO_CHARS || out.lines().count() > MAX_BIO_LINES {
        return Err(ProfileError::BioTooLong);
    }
    Ok(out)
}

/// Strips an ASCII-case-insensitive prefix.
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// The host of an `http://` or `https://` URL, as written, if the URL is one profiles accept:
/// printable ASCII with no spaces or backslashes, at most [`MAX_LINK_URL_LEN`] bytes, no
/// `user@` part, a DNS name or bracketed IPv6 host, and an optional numeric port.
pub fn link_host(url: &str) -> Option<&str> {
    check_url(url).ok()
}

fn check_url(url: &str) -> Result<&str, LinkError> {
    let rest = strip_prefix_ci(url, "https://").or_else(|| strip_prefix_ci(url, "http://"));
    let Some(rest) = rest else {
        return Err(LinkError::Scheme);
    };
    if url.len() > MAX_LINK_URL_LEN {
        return Err(LinkError::TooLong);
    }
    // Backslashes count as slashes in browsers, which would make the shown host lie.
    if !url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
        return Err(LinkError::Url);
    }
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    // `https://good.example@evil.example` goes to evil.example.
    if authority.contains('@') {
        return Err(LinkError::Url);
    }
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']').ok_or(LinkError::Url)?;
        let inner = &authority[1..end];
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(LinkError::Url);
        }
        let after = &authority[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(port) => Some(port),
            None if after.is_empty() => None,
            None => return Err(LinkError::Url),
        };
        (&authority[..=end], port)
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        let label_ok = |l: &str| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if host.is_empty() || !host.split('.').all(label_ok) {
            return Err(LinkError::Url);
        }
        (host, port)
    };
    if let Some(port) = port
        && (!port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err())
    {
        return Err(LinkError::Url);
    }
    Ok(host)
}

/// Trims and checks one link. The label may be empty.
pub fn clean_link(label: &str, url: &str) -> Result<ProfileLink, LinkError> {
    let label = label.trim();
    if label.chars().count() > MAX_LINK_LABEL_CHARS || label.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err(LinkError::Label);
    }
    let url = url.trim();
    check_url(url)?;
    Ok(ProfileLink { label: label.to_owned(), url: url.to_owned() })
}

/// Cleans every field, or says what's wrong with the first bad one.
pub fn clean_profile(raw: &UserProfile) -> Result<UserProfile, ProfileError> {
    if raw.links.len() > MAX_LINKS {
        return Err(ProfileError::TooManyLinks);
    }
    let links = raw
        .links
        .iter()
        .enumerate()
        .map(|(i, l)| clean_link(&l.label, &l.url).map_err(|e| ProfileError::Link(i, e)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(UserProfile { bio: clean_bio(&raw.bio)?, banner: raw.banner, links })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bios_are_trimmed_and_bounded() {
        assert_eq!(clean_bio("  hi there \r\n"), Ok("hi there".into()));
        assert_eq!(clean_bio(""), Ok(String::new()));
        assert_eq!(clean_bio("a\r\n\r\n\r\n\r\nb  \nc"), Ok("a\n\nb\nc".into()));
        assert_eq!(clean_bio(&"é".repeat(MAX_BIO_CHARS)).map(|b| b.chars().count()), Ok(MAX_BIO_CHARS));
        assert_eq!(clean_bio(&"x".repeat(MAX_BIO_CHARS + 1)), Err(ProfileError::BioTooLong));
        assert_eq!(clean_bio(&"x\n".repeat(MAX_BIO_LINES + 1)), Err(ProfileError::BioTooLong));
        assert_eq!(clean_bio("tab\there"), Err(ProfileError::BioInvalid));
        assert_eq!(clean_bio("bell\u{7}"), Err(ProfileError::BioInvalid));
        assert_eq!(clean_bio("flip \u{202E}txet"), Err(ProfileError::BioInvalid));
    }

    #[test]
    fn link_urls_must_be_plain_web_addresses() {
        assert_eq!(link_host("https://example.com"), Some("example.com"));
        assert_eq!(link_host("HTTP://Sub.Example.com:8080/a/b?c=d#e"), Some("Sub.Example.com"));
        assert_eq!(link_host("https://[2001:db8::1]:443/x"), Some("[2001:db8::1]"));
        assert_eq!(link_host("https://localhost"), Some("localhost"));
        assert_eq!(link_host("https://192.168.1.10/"), Some("192.168.1.10"));

        let err = |url: &str| clean_link("", url).unwrap_err();
        assert_eq!(err("javascript:alert(1)"), LinkError::Scheme);
        assert_eq!(err("file:///etc/passwd"), LinkError::Scheme);
        assert_eq!(err("ftp://example.com"), LinkError::Scheme);
        assert_eq!(err("example.com"), LinkError::Scheme);
        assert_eq!(err("https://"), LinkError::Url);
        assert_eq!(err("https:///path"), LinkError::Url);
        assert_eq!(err("https://exa mple.com"), LinkError::Url);
        assert_eq!(err("https://example.com/\u{7}"), LinkError::Url);
        assert_eq!(err("https://exämple.com"), LinkError::Url);
        assert_eq!(err("https://good.example@evil.example"), LinkError::Url);
        assert_eq!(err("https://evil.example\\@good.example"), LinkError::Url);
        assert_eq!(err("https://example.com:http"), LinkError::Url);
        assert_eq!(err("https://example..com"), LinkError::Url);
        assert_eq!(err("https://-bad.example"), LinkError::Url);
        assert_eq!(err("https://%65vil.example"), LinkError::Url);
        assert_eq!(err("https://[::1"), LinkError::Url);
        assert_eq!(err("https://[dead]/"), LinkError::Url);
        assert_eq!(err(&format!("https://example.com/{}", "a".repeat(MAX_LINK_URL_LEN))), LinkError::TooLong);
    }

    #[test]
    fn link_labels_are_trimmed_and_bounded() {
        let link = clean_link("  My site ", " https://example.com/me ").unwrap();
        assert_eq!(link, ProfileLink { label: "My site".into(), url: "https://example.com/me".into() });
        assert_eq!(link.host().as_deref(), Some("example.com"));
        assert!(clean_link("", "https://example.com").is_ok());
        assert_eq!(clean_link(&"x".repeat(MAX_LINK_LABEL_CHARS + 1), "https://a.b"), Err(LinkError::Label));
        assert_eq!(clean_link("two\nlines", "https://a.b"), Err(LinkError::Label));
        assert_eq!(clean_link("\u{202E}moc.live", "https://a.b"), Err(LinkError::Label));
    }

    #[test]
    fn profiles_are_cleaned_as_a_whole() {
        let link = |url: &str| ProfileLink { label: String::new(), url: url.into() };
        let raw = UserProfile { bio: " hi ".into(), banner: Some([1, 2, 3]), links: vec![link(" https://a.example ")] };
        let clean = clean_profile(&raw).unwrap();
        assert_eq!(clean.bio, "hi");
        assert_eq!(clean.links[0].url, "https://a.example");
        assert_eq!(clean.banner, Some([1, 2, 3]));

        let many = UserProfile { links: vec![link("https://a.example"); MAX_LINKS + 1], ..Default::default() };
        assert_eq!(clean_profile(&many), Err(ProfileError::TooManyLinks));
        let bad =
            UserProfile { links: vec![link("https://a.example"), link("data:text/html,x")], ..Default::default() };
        assert_eq!(clean_profile(&bad), Err(ProfileError::Link(1, LinkError::Scheme)));
        assert!(UserProfile::default().is_empty());
    }
}
