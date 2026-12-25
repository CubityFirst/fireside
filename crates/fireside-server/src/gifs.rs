//! GIF search: the `[gifs]` table in `config.toml`.
//!
//! The server only hands its KLIPY app key to signed-in members; clients search KLIPY
//! themselves. KLIPY's terms require API calls and media loads to come from the user's app
//! rather than a partner's server, so there's no proxy here (see `fireside_proto::gifs`).

use fireside_proto::gifs::{AppKey, ContentFilter, GifSearch};
use serde::{Deserialize, Serialize};

/// `[gifs]` in `config.toml`. Without a key, GIF search is off and clients show no GIF button.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(default)]
pub struct GifsConfig {
    /// App key from KLIPY's partner panel (<https://docs.klipy.com/getting-started>). Every member of the
    /// server receives it, because their clients call KLIPY directly.
    pub klipy_app_key: Option<AppKey>,
    /// `"off"`, `"low"`, `"medium"` or `"high"`. Unset leaves it to the key's partner panel
    /// settings.
    pub content_filter: Option<ContentFilter>,
}

impl GifsConfig {
    /// What to tell clients after the welcome, or `None` when GIF search is off.
    pub fn offer(&self) -> Option<GifSearch> {
        let key = self.klipy_app_key.as_ref()?;
        let key = AppKey(key.as_str().trim().to_owned());
        key.is_valid().then_some(GifSearch { app_key: key, content_filter: self.content_filter })
    }

    /// One line for the startup log. Never includes the key.
    pub fn describe(&self) -> &'static str {
        match (&self.klipy_app_key, self.offer()) {
            (_, Some(_)) => "GIF search (KLIPY) is on",
            (Some(key), None) if !key.as_str().trim().is_empty() => {
                "GIF search is off: gifs.klipy_app_key in config.toml isn't a valid KLIPY app key"
            }
            _ => "GIF search is off (set gifs.klipy_app_key in config.toml to turn it on)",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const KEY: &str = "0123456789abcdefABCDEF0123456789abcdefABCDEF0123456789abcdef0123";

    #[test]
    fn no_key_means_no_gifs() {
        assert_eq!(GifsConfig::default().offer(), None);
        let blank = GifsConfig { klipy_app_key: Some(AppKey("   ".into())), content_filter: None };
        assert_eq!(blank.offer(), None);
        assert!(blank.describe().contains("off"));
        // A config file from before GIFs existed loads with them off.
        let old: Config = toml::from_str("name = \"Old\"\n").unwrap();
        assert_eq!(old.gifs.offer(), None);
    }

    #[test]
    fn a_key_turns_it_on() {
        let config: Config =
            toml::from_str(&format!("[gifs]\nklipy_app_key = \" {KEY} \"\ncontent_filter = \"medium\"\n")).unwrap();
        let offer = config.gifs.offer().expect("on");
        assert_eq!(offer.app_key.as_str(), KEY, "surrounding spaces are trimmed");
        assert_eq!(offer.content_filter, Some(ContentFilter::Medium));
        assert_eq!(config.gifs.describe(), "GIF search (KLIPY) is on");
        assert!(!config.gifs.describe().contains(KEY));
        assert!(!format!("{config:?}").contains(KEY), "Debug output hides the key");
    }

    #[test]
    fn a_malformed_key_is_refused() {
        let bad = GifsConfig { klipy_app_key: Some(AppKey("abc/../def?x=1&y=2".into())), content_filter: None };
        assert_eq!(bad.offer(), None);
        assert!(bad.describe().contains("isn't a valid"));
    }

    #[test]
    fn saving_keeps_the_key() {
        let mut config = Config::default();
        config.gifs.klipy_app_key = Some(AppKey(KEY.into()));
        let text = toml::to_string_pretty(&config).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.gifs, config.gifs);
    }
}
