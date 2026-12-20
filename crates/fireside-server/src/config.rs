use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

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
    /// `host:port` other people use to reach this server. Only used to print the invite link.
    pub public_address: String,
    /// Minimum identity security level. Each level doubles the work needed to make an identity.
    pub min_security_level: u8,
    pub max_clients: usize,
    /// SHA-256 (hex) of the server icon in the database. Set it with
    /// `fireside-server icon <file>` or from a client's server settings.
    pub icon: Option<String>,
    /// Custom emoji: name to SHA-256 (hex) of the image in the database. Admins add them from a
    /// client's server settings.
    pub emoji: BTreeMap<String, String>,
    /// GIF search. Off until `klipy_app_key` is set.
    pub gifs: crate::gifs::GifsConfig,
    /// The IRC gateway. Off unless `enabled = true`.
    pub irc: IrcConfig,
    /// Largest size, frame rate and bitrate a screen share may use (the `[screen_share]` table).
    pub screen_share: crate::video::ScreenShareConfig,
    /// Store and forward end-to-end encrypted direct messages between people who use this
    /// server. The server can't read them; it sees who sent what to whom, when, and how big.
    pub direct_messages: bool,
    /// Days an undelivered direct message is kept before it's deleted.
    pub dm_retention_days: u32,
    /// Most undelivered direct messages kept for one recipient. Further ones are refused until
    /// they connect and collect them.
    pub dm_max_queued: u32,
    /// Most undelivered direct messages one person can have waiting for one recipient, so a
    /// single sender can't fill someone's whole inbox.
    pub dm_max_per_sender: u32,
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
            gifs: Default::default(),
            irc: IrcConfig::default(),
            screen_share: Default::default(),
            direct_messages: true,
            dm_retention_days: 30,
            dm_max_queued: 500,
            dm_max_per_sender: 100,
        }
    }
}

impl Config {
    pub fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        if path.exists() {
            let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            return toml::from_str(&text).with_context(|| format!("parsing {}", path.display()));
        }
        let config = Self::default();
        std::fs::write(path, toml::to_string_pretty(&config)?)
            .with_context(|| format!("writing {}", path.display()))?;
        tracing::info!("wrote default config to {}", path.display());
        Ok(config)
    }

    /// Rewrites the file. Admins change settings from their client, so this is the source of truth
    /// for both hand edits (while the server is stopped) and live edits.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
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
            emoji: self
                .emoji
                .iter()
                .filter_map(|(name, hex)| {
                    let image = fireside_proto::image::from_hex(hex)?;
                    Some(fireside_proto::CustomEmoji { name: name.clone(), image })
                })
                .collect(),
            direct_messages: self.direct_messages,
        }
    }

    /// The host part of `public_address`, if one is set.
    pub fn public_host(&self) -> Option<String> {
        let address = self.public_address.trim();
        if address.is_empty() {
            return None;
        }
        if let Some(rest) = address.strip_prefix('[') {
            return rest.split(']').next().map(str::to_owned);
        }
        match address.rsplit_once(':') {
            // A bare IPv6 address has more than one colon and no port.
            Some((host, port)) if !host.contains(':') && port.parse::<u16>().is_ok() => Some(host.to_owned()),
            _ => Some(address.to_owned()),
        }
    }

    pub fn invite_address(&self) -> String {
        if self.public_address.trim().is_empty() {
            format!("localhost:{}", self.bind.port())
        } else {
            self.public_address.trim().to_owned()
        }
    }
}
