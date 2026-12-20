use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;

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
