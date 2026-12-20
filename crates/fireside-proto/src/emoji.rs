//! A server's own emoji. Messages carry them as plain `:name:` text, and clients draw the image
//! for names the server has. The list rides on [`ServerInfo`](crate::ServerInfo), and the images
//! are fetched by hash like avatars.

use serde::{Deserialize, Serialize};

use crate::ImageHash;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CustomEmoji {
    /// Lowercase letters, digits and `_`, without the colons. See [`clean_name`].
    pub name: String,
    /// Fetch the bytes with [`ClientMsg::FetchImage`](crate::ClientMsg::FetchImage).
    pub image: ImageHash,
}

/// Most emoji a server keeps.
pub const MAX_EMOJI: usize = 100;
/// Largest emoji image a server accepts. Everyone downloads every emoji, so this is smaller
/// than an avatar.
pub const MAX_EMOJI_BYTES: usize = 256 * 1024;
pub const MIN_NAME_CHARS: usize = 2;
pub const MAX_NAME_CHARS: usize = 32;

/// Trims, drops surrounding colons and lowercases. `None` unless what's left is
/// [`MIN_NAME_CHARS`]..=[`MAX_NAME_CHARS`] ASCII letters, digits or `_`.
pub fn clean_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let name = name.strip_prefix(':').unwrap_or(name);
    let name = name.strip_suffix(':').unwrap_or(name);
    let ok = (MIN_NAME_CHARS..=MAX_NAME_CHARS).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    ok.then(|| name.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name(" :Party_Parrot: "), Some("party_parrot".into()));
        assert_eq!(clean_name("ok2"), Some("ok2".into()));
        assert_eq!(clean_name("x"), None);
        assert_eq!(clean_name("has space"), None);
        assert_eq!(clean_name("dash-ed"), None);
        assert_eq!(clean_name("café"), None);
        assert_eq!(clean_name(&"a".repeat(MAX_NAME_CHARS + 1)), None);
    }
}
