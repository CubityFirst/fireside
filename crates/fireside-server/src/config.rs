use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use fireside_proto::{CustomEmoji, EmojiId, Sound, SoundId};
use serde::{Deserialize, Serialize};

use crate::private;

/// `config.toml` in the data directory. Written with defaults on first run.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct Config {
    /// Name shown in clients' server list.
    pub name: String,
    /// Message of the day, shown when someone joins.
    pub motd: String,
    /// UDP address to listen on.
    pub bind: SocketAddr,
    /// `host:port` other people use to reach this server: for the invite link, the IRC server's name
    /// and self-signed certificate, and where browsers connect unless `web.webtransport_address` is set.
    pub public_address: String,
    /// Minimum identity security level. Each level doubles the work needed to make an identity.
    pub min_security_level: u8,
    pub max_clients: usize,
    /// SHA-256 (hex) of the server icon in the database. Set it with
    /// `fireside-server icon <file>` or from a client's server settings.
    pub icon: Option<String>,
    /// Custom emoji by name. Admins add them from a client's server settings.
    pub emoji: BTreeMap<String, Emoji>,
    /// The id the next new emoji gets. Ids aren't reused, so an emoji in an old message never
    /// turns into a different one.
    pub next_emoji_id: EmojiId,
    /// The soundboard (`[[sounds]]`), in the order clients show it. Admins add sounds from a
    /// client's server settings.
    pub sounds: Vec<SoundEntry>,
    /// The id the next new sound gets. Ids aren't reused, so someone's entry sound never turns
    /// into a different one.
    pub next_sound_id: SoundId,
    /// GIF search. Off until `klipy_app_key` is set.
    pub gifs: crate::gifs::GifsConfig,
    /// The IRC gateway. Off unless `enabled = true`.
    pub irc: IrcConfig,
    /// Largest size, frame rate and bitrate a screen share may use (the `[screen_share]` table).
    pub screen_share: crate::video::ScreenShareConfig,
    /// Store and forward end-to-end encrypted direct messages between people who use this
    /// server. The server can't read them; it sees who sent what to whom, when, and how big.
    pub direct_messages: bool,
    /// Largest size, frame rate and bitrate of each camera, and how many cameras one person may
    /// have on at once (the `[camera]` table).
    pub camera: crate::video::CameraConfig,
    /// Files people attach to messages (the `[attachments]` table).
    pub attachments: crate::attachments::Config,
    /// Days an undelivered direct message is kept before it's deleted, and the files sent with
    /// one, delivered or not.
    pub dm_retention_days: u32,
    /// Most undelivered direct messages kept for one recipient. Further ones are refused until
    /// they connect and collect them.
    pub dm_max_queued: u32,
    /// Most undelivered direct messages one person can have waiting for one recipient, so a
    /// single sender can't fill someone's whole inbox.
    pub dm_max_per_sender: u32,
    /// Days after first connecting that someone counts as a newcomer for direct messages. Until
    /// then the two limits below apply to them, so identities made for the purpose can't fill an
    /// inbox and shut everyone else out. 0 treats everyone alike.
    pub dm_newcomer_days: u32,
    /// Most undelivered direct messages a newcomer can have waiting for one recipient.
    pub dm_max_per_newcomer: u32,
    /// Most undelivered direct messages all newcomers together can have waiting for one
    /// recipient. The rest of `dm_max_queued` is for people who have been here longer.
    pub dm_max_from_newcomers: u32,
    /// The browser side: a site with the web client, and WebTransport on `bind`'s port.
    pub web: WebConfig,
    /// How much webhooks may send (the `[webhooks]` table).
    pub webhooks: crate::integrations::WebhooksConfig,
    /// Apps with slash commands (the `[apps]` table).
    pub apps: crate::integrations::AppsConfig,
    /// Signing in with an OpenID Connect provider. Off unless `enabled = true`.
    pub oidc: OidcConfig,
}

/// One custom emoji in `config.toml`: `[emoji.<name>]` with its `id` and `image`, the SHA-256
/// (hex) of the image in the database.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(from = "StoredEmoji")]
pub struct Emoji {
    /// 0 until [`Config::assign_emoji_ids`] gives it one.
    pub id: EmojiId,
    pub image: String,
}

/// One soundboard sound in `config.toml`: its `id`, `name`, and `clip`, the SHA-256 (hex) of
/// the clip in the database.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SoundEntry {
    pub id: SoundId,
    pub name: String,
    pub clip: String,
}

/// What `[emoji]` entries have looked like: a table, or before ids, just `name = "<hash>"`.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredEmoji {
    Entry { id: EmojiId, image: String },
    Hash(String),
}

impl From<StoredEmoji> for Emoji {
    fn from(stored: StoredEmoji) -> Self {
        match stored {
            StoredEmoji::Entry { id, image } => Self { id, image },
            StoredEmoji::Hash(image) => Self { id: 0, image },
        }
    }
}

/// `[irc]` in `config.toml`: lets ordinary IRC clients read and write the text channels.
///
/// People sign in with an IRC password made by `fireside-server irc password <user>`, so every IRC
/// user is a real identity: bans, admin rights and the minimum security level all apply.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct IrcConfig {
    pub enabled: bool,
    /// TCP address for IRC over TLS (the usual port is 6697).
    pub tls_bind: SocketAddr,
    /// TCP address for plaintext IRC (usually 6667). Off unless set. Passwords are only accepted
    /// on it from the same machine, e.g. a bouncer or a TLS proxy in front of it.
    pub plain_bind: Option<SocketAddr>,
    /// PEM certificate chain and private key, e.g. from Let's Encrypt. Without them the server
    /// makes a self-signed certificate (`irc-cert.pem`) and logs its fingerprint for pinning.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Recent messages replayed when an IRC client joins a channel (to clients that understand
    /// message timestamps, but not to those with `draft/chathistory`, which fetch history
    /// themselves). 0 turns it off.
    pub history_on_join: usize,
    /// Most IRC connections from one IP address, signed in or not.
    pub max_connections_per_ip: usize,
}

impl Default for IrcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            tls_bind: SocketAddr::from(([0, 0, 0, 0], 6697)),
            plain_bind: None,
            tls_cert: None,
            tls_key: None,
            history_on_join: 20,
            max_connections_per_ip: 5,
        }
    }
}

/// `[web]` in config.toml. Off by default.
///
/// The site is plain HTTP, meant to sit behind an HTTPS proxy such as a Cloudflare tunnel.
/// Browsers then connect straight to the server's UDP port over WebTransport, which no such proxy
/// carries, and check its certificate against the hashes the site publishes.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct WebConfig {
    /// Serve the site and accept browsers over WebTransport. Needs `domain`.
    pub enabled: bool,
    /// The site's public host name, e.g. `chat.example.com`: where the proxy serves it. Browsers
    /// sign in for this name.
    pub domain: String,
    /// TCP address for the plain-HTTP site. Point the proxy here. Keep it on loopback unless the
    /// proxy runs on another machine.
    pub http_bind: SocketAddr,
    /// `host` or `host:port` where browsers reach this server's UDP port directly, not through
    /// the proxy. Defaults to `public_address`; the port defaults to `bind`'s.
    pub webtransport_address: String,
    /// Folder holding a build of the browser client; a relative one is inside the data directory.
    /// Without one, the site shows the server's status and invite link. A server updated from
    /// Server settings puts the release's build here (see `crate::update`), so the account it
    /// runs as needs to be able to write to the folder.
    pub site_dir: Option<PathBuf>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            domain: String::new(),
            http_bind: SocketAddr::from(([127, 0, 0, 1], 7780)),
            webtransport_address: String::new(),
            site_dir: None,
        }
    }
}

/// `[oidc]` in config.toml: lets people sign in with an account at an OpenID Connect provider, on
/// top of their identity (see [`crate::sign_in`]). Needs `[web]`, whose site they sign in on.
///
/// The client secret isn't here: it's read from the environment variable
/// `FIRESIDE_OIDC_CLIENT_SECRET`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
pub struct OidcConfig {
    pub enabled: bool,
    /// The provider's address, exactly as it gives it: `<issuer>/.well-known/openid-configuration`
    /// says the rest.
    pub issuer: String,
    /// What to call it: "Sign in with …". Its host name unless set.
    pub name: String,
    /// This server's client id there. `FIRESIDE_OIDC_CLIENT_ID` goes before it.
    pub client_id: String,
    /// Turn away anyone who isn't signed in, IRC included.
    pub required: bool,
    /// Days until someone has to sign in again. Their groups there are read each time they do.
    pub session_days: u32,
    /// Give the highest role with the Administrator permission to whoever has `admin` among their
    /// `roles` at the provider, for as long as they're signed in.
    pub admins: bool,
    /// The address of this server's site, if it isn't `https://<web.domain>`: to try it on
    /// `http://localhost:7780`.
    pub site_url: String,
    /// Which role each group at the provider gives (the `[oidc.groups]` table), for as long as
    /// someone's signed in. Groups that aren't here give nothing.
    pub groups: BTreeMap<String, String>,
}

impl Default for OidcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            issuer: String::new(),
            name: String::new(),
            client_id: String::new(),
            required: false,
            session_days: 30,
            admins: true,
            site_url: String::new(),
            groups: BTreeMap::new(),
        }
    }
}

/// `host`, `host:port`, `[v6]`, `[v6]:port` or a bare IPv6 address, as host and port.
fn split_host_port(address: &str) -> (&str, Option<u16>) {
    if let Some(rest) = address.strip_prefix('[') {
        let (host, after) = rest.split_once(']').unwrap_or((rest, ""));
        return (host, after.strip_prefix(':').and_then(|p| p.parse().ok()));
    }
    match address.rsplit_once(':') {
        // A bare IPv6 address has more than one colon and no port.
        Some((host, port)) if !host.contains(':') => match port.parse() {
            Ok(port) => (host, Some(port)),
            Err(_) => (address, None),
        },
        _ => (address, None),
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: "My Fireside".into(),
            motd: "Pull up a chair.".into(),
            bind: SocketAddr::from(([0, 0, 0, 0], fireside_proto::DEFAULT_PORT)),
            public_address: String::new(),
            min_security_level: fireside_identity::DEFAULT_SECURITY_LEVEL,
            max_clients: 64,
            icon: None,
            emoji: BTreeMap::new(),
            next_emoji_id: 1,
            sounds: Vec::new(),
            next_sound_id: 1,
            gifs: Default::default(),
            irc: IrcConfig::default(),
            screen_share: Default::default(),
            direct_messages: true,
            camera: Default::default(),
            attachments: Default::default(),
            dm_retention_days: 30,
            dm_max_queued: 500,
            dm_max_per_sender: 100,
            dm_newcomer_days: 7,
            dm_max_per_newcomer: 10,
            dm_max_from_newcomers: 100,
            web: WebConfig::default(),
            webhooks: Default::default(),
            apps: Default::default(),
            oidc: Default::default(),
        }
    }
}

impl Config {
    pub fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        if path.exists() {
            return Self::load(path);
        }
        let config = Self::default();
        private::write(path, toml::to_string_pretty(&config)?.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
        tracing::info!("wrote default config to {}", path.display());
        Ok(config)
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Rewrites the file. Admins change settings from their client, so this is the source of truth
    /// for both hand edits (while the server is stopped) and live edits.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let tmp = path.with_extension("toml.tmp");
        private::write(&tmp, toml::to_string_pretty(self)?.as_bytes())
            .with_context(|| format!("writing {}", tmp.display()))?;
        private::replace(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }

    pub fn icon_hash(&self) -> Option<fireside_proto::ImageHash> {
        self.icon.as_deref().and_then(fireside_proto::image::from_hex)
    }

    pub fn server_info(&self) -> fireside_proto::ServerInfo {
        fireside_proto::ServerInfo {
            name: self.name.clone(),
            motd: self.motd.clone(),
            min_security_level: self.min_security_level,
            icon: self.icon_hash(),
            emoji: self.custom_emoji(),
            direct_messages: self.direct_messages,
            sounds: self.sounds(),
            attachments: self.attachments.limits(),
        }
    }

    /// The soundboard as clients see it.
    pub fn sounds(&self) -> Vec<Sound> {
        self.sounds
            .iter()
            .filter_map(|e| {
                let clip = fireside_proto::image::from_hex(&e.clip)?;
                Some(Sound { id: e.id, name: e.name.clone(), clip })
            })
            .collect()
    }

    /// An id no sound has had.
    pub fn new_sound_id(&mut self) -> SoundId {
        let id = self.next_sound_id.max(1).max(self.sounds.iter().map(|e| e.id + 1).max().unwrap_or(1));
        self.next_sound_id = id + 1;
        id
    }

    /// The emoji as clients see them.
    pub fn custom_emoji(&self) -> Vec<CustomEmoji> {
        self.emoji
            .iter()
            .filter(|(_, e)| e.id != 0)
            .filter_map(|(name, e)| {
                let image = fireside_proto::image::from_hex(&e.image)?;
                Some(CustomEmoji { id: e.id, name: name.clone(), image })
            })
            .collect()
    }

    /// An id no emoji has had.
    pub fn new_emoji_id(&mut self) -> EmojiId {
        let id = self.next_emoji_id.max(1).max(self.emoji.values().map(|e| e.id + 1).max().unwrap_or(1));
        self.next_emoji_id = id + 1;
        id
    }

    /// Gives an id to each emoji from before they had them (in a config file from then). True if
    /// there were any, so messages that name them should be [tagged](fireside_proto::emoji::tag).
    pub fn assign_emoji_ids(&mut self) -> bool {
        let names: Vec<String> = self.emoji.iter().filter(|(_, e)| e.id == 0).map(|(n, _)| n.clone()).collect();
        for name in &names {
            let id = self.new_emoji_id();
            self.emoji.get_mut(name).expect("listed above").id = id;
        }
        !names.is_empty()
    }

    /// The host part of `public_address`, if one is set.
    pub fn public_host(&self) -> Option<String> {
        let address = self.public_address.trim();
        (!address.is_empty()).then(|| split_host_port(address).0.to_owned())
    }

    /// Where browsers open their WebTransport session (see [`WebConfig::webtransport_address`]).
    pub fn webtransport_url(&self) -> String {
        let address = [&self.web.webtransport_address, &self.public_address]
            .into_iter()
            .map(|a| a.trim())
            .find(|a| !a.is_empty())
            .unwrap_or("localhost");
        let (host, port) = split_host_port(address);
        let host = if host.contains(':') { format!("[{host}]") } else { host.to_owned() };
        let port = port.unwrap_or(self.bind.port());
        format!("https://{host}:{port}{}", fireside_proto::WEBTRANSPORT_PATH)
    }

    /// The host browsers connect to for WebTransport, which goes in its certificate.
    pub fn webtransport_host(&self) -> String {
        let url = self.webtransport_url();
        let authority = url.trim_start_matches("https://").split('/').next().unwrap_or_default();
        split_host_port(authority).0.to_owned()
    }

    pub fn invite_address(&self) -> String {
        if self.public_address.trim().is_empty() {
            format!("localhost:{}", self.bind.port())
        } else {
            self.public_address.trim().to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_hosts_and_ports() {
        assert_eq!(split_host_port("chat.example.com"), ("chat.example.com", None));
        assert_eq!(split_host_port("chat.example.com:7710"), ("chat.example.com", Some(7710)));
        assert_eq!(split_host_port("[::1]:7710"), ("::1", Some(7710)));
        assert_eq!(split_host_port("[::1]"), ("::1", None));
        assert_eq!(split_host_port("2001:db8::1"), ("2001:db8::1", None));
    }

    #[test]
    fn webtransport_url_falls_back_to_the_public_address_and_bind_port() {
        let mut config = Config { bind: SocketAddr::from(([0, 0, 0, 0], 7710)), ..Default::default() };
        assert_eq!(config.webtransport_url(), "https://localhost:7710/fireside");
        config.public_address = "voice.example.com".into();
        assert_eq!(config.webtransport_url(), "https://voice.example.com:7710/fireside");
        assert_eq!(config.webtransport_host(), "voice.example.com");
        config.web.webtransport_address = "2001:db8::1".into();
        assert_eq!(config.webtransport_url(), "https://[2001:db8::1]:7710/fireside");
        assert_eq!(config.webtransport_host(), "2001:db8::1");
        config.web.webtransport_address = "203.0.113.7:9000".into();
        assert_eq!(config.webtransport_url(), "https://203.0.113.7:9000/fireside");
    }

    #[test]
    fn sounds_are_saved_and_ids_not_reused() {
        let mut config = Config::default();
        let clip = fireside_proto::image::to_hex(&[7; 32]);
        for name in ["air horn", "drum roll"] {
            let id = config.new_sound_id();
            config.sounds.push(SoundEntry { id, name: name.into(), clip: clip.clone() });
        }
        let mut again: Config = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(again.sounds, config.sounds);
        assert_eq!(
            again.server_info().sounds.iter().map(|s| (s.id, s.name.as_str())).collect::<Vec<_>>(),
            [(1, "air horn"), (2, "drum roll")]
        );
        again.sounds.pop();
        assert_eq!(again.new_sound_id(), 3);
    }

    #[test]
    fn emoji_from_before_ids_get_them() {
        let hash = "ab".repeat(32);
        let mut config: Config =
            toml::from_str(&format!("[emoji]\nparrot = \"{hash}\"\n\n[emoji.fire]\nid = 5\nimage = \"{hash}\"\n"))
                .unwrap();
        assert!(config.custom_emoji().iter().all(|e| e.name == "fire"), "no id, not offered yet");
        assert!(config.assign_emoji_ids());
        assert!(!config.assign_emoji_ids());
        let ids: Vec<_> = config.custom_emoji().iter().map(|e| (e.name.clone(), e.id)).collect();
        assert_eq!(ids, [("fire".to_owned(), 5), ("parrot".to_owned(), 6)], "past any id already taken");

        // Saved as tables, read back the same; a deleted emoji's id isn't given out again.
        let mut again: Config = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(again.emoji, config.emoji);
        again.emoji.remove("parrot");
        assert_eq!(again.new_emoji_id(), 7);
    }
}
