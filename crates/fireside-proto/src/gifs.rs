//! GIF search, offered by servers whose operator configured a [KLIPY](https://klipy.com) app key.
//!
//! KLIPY's terms say API calls and media loads must come from the user's app, not through a
//! partner's server, so the server doesn't search on anyone's behalf. It hands its key to
//! signed-in members ([`crate::ServerMsg::GifSearch`]) and each client talks to KLIPY directly.
//! A server without a key never sends it, and clients don't show the GIF button there.

use serde::{Deserialize, Serialize};

/// Shortest and longest app key a client will use. KLIPY's keys are 64 characters today.
pub const APP_KEY_LEN: std::ops::RangeInclusive<usize> = 16..=128;

/// A KLIPY app key. It goes in the path of every API URL, so only ASCII letters and digits are
/// accepted (see [`AppKey::is_valid`]). `Debug` doesn't print it, so it can't end up in logs.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Default)]
#[serde(transparent)]
pub struct AppKey(pub String);

impl AppKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this looks like a key. A server could send anything; a key with `/`, `?` or `%`
    /// in it would point the client's requests at some other path.
    pub fn is_valid(&self) -> bool {
        APP_KEY_LEN.contains(&self.0.len()) && self.0.bytes().all(|b| b.is_ascii_alphanumeric())
    }
}

impl std::fmt::Debug for AppKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AppKey(…)")
    }
}

/// How strict KLIPY's own content filter is, passed with every search. `None` leaves it to
/// whatever the key's owner set in KLIPY's partner panel.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ContentFilter {
    Off,
    Low,
    Medium,
    High,
}

impl ContentFilter {
    /// The value KLIPY's `content_filter` parameter takes.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// What a client needs to search GIFs for this server.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GifSearch {
    pub app_key: AppKey,
    pub content_filter: Option<ContentFilter>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_must_be_plain_alphanumerics() {
        assert!(AppKey("a1".repeat(32)).is_valid());
        assert!(!AppKey(String::new()).is_valid());
        assert!(!AppKey("short".into()).is_valid());
        assert!(!AppKey(format!("{}/../gifs", "a".repeat(20))).is_valid());
        assert!(!AppKey(format!("{}?x=1", "a".repeat(20))).is_valid());
        assert!(!AppKey(format!("{}%2F", "a".repeat(20))).is_valid());
        assert!(!AppKey("a".repeat(129)).is_valid());
    }

    #[test]
    fn debug_hides_the_key() {
        let search = GifSearch { app_key: AppKey("secretsecretsecret".into()), content_filter: None };
        assert!(!format!("{search:?}").contains("secret"));
    }
}
