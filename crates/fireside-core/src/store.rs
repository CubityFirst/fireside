//! On-disk client state: the identity and the server list.
//!
//! Lives in the platform config directory (e.g. `%APPDATA%\Fireside` on Windows). Set
//! `FIRESIDE_HOME` to use another directory, e.g. to run two clients with different identities
//! on one machine.

use std::path::{Path, PathBuf};

use anyhow::Context;
use fireside_identity::Identity;
use serde::{Deserialize, Serialize};

pub struct Paths {
    pub dir: PathBuf,
}

impl Paths {
    pub fn locate() -> anyhow::Result<Self> {
        if let Some(dir) = std::env::var_os("FIRESIDE_HOME") {
            return Ok(Self { dir: PathBuf::from(dir) });
        }
        let dirs = directories::ProjectDirs::from("", "", "Fireside").context("no home directory")?;
        Ok(Self { dir: dirs.config_dir().to_path_buf() })
    }

    pub fn identity(&self) -> PathBuf {
        self.dir.join("identity.toml")
    }

    pub fn servers(&self) -> PathBuf {
        self.dir.join("servers.toml")
    }
}

/// Loads the identity, creating one on first run.
pub fn load_or_create_identity(path: &Path) -> anyhow::Result<Identity> {
    if path.exists() {
        return Identity::load(path).with_context(|| format!("loading identity from {}", path.display()));
    }
    let nickname = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .and_then(|n| fireside_proto::clean_nickname(&n))
        .unwrap_or_else(|| "Wanderer".to_owned());
    let identity = Identity::generate(nickname)?;
    identity.save(path)?;
    tracing::info!(uid = %identity.uid(), "created a new identity at {}", path.display());
    Ok(identity)
}

/// A saved server.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub id: u64,
    /// Display name; replaced by the server's own name after connecting.
    pub name: String,
    pub address: String,
    /// Pinned certificate fingerprint. Learned on first connect if the invite didn't carry one.
    pub fingerprint: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct BookmarkFile {
    #[serde(default, rename = "server")]
    servers: Vec<Bookmark>,
}

pub fn load_bookmarks(path: &Path) -> anyhow::Result<Vec<Bookmark>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    let file: BookmarkFile = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(file.servers)
}

pub fn save_bookmarks(path: &Path, servers: &[Bookmark]) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = toml::to_string_pretty(&BookmarkFile { servers: servers.to_vec() })?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}
