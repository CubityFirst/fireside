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

    pub fn invite_address(&self) -> String {
        if self.public_address.trim().is_empty() {
            format!("localhost:{}", self.bind.port())
        } else {
            self.public_address.trim().to_owned()
        }
    }
}
