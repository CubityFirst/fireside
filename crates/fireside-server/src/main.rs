//! `fireside-server`: a self-hosted Fireside server.
//!
//! ```text
//! fireside-server                      # run, using ./fireside-data
//! fireside-server --data /srv/fireside # run with another data directory
//! fireside-server token --group admin  # mint a one-time privilege key
//! fireside-server icon logo.png        # set the server icon (or --clear)
//! ```

mod config;
mod conn;
mod db;
mod gifs;
mod hub;
mod slow_mode;
mod tls;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::{Arc, RwLock, RwLockReadGuard};

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::db::Db;
use crate::hub::Hub;

#[derive(Parser)]
#[command(version, about = "Self-hosted Fireside voice and text server")]
struct Cli {
    /// Directory for config.toml, the certificate and the database.
    #[arg(long, global = true, default_value = "fireside-data", env = "FIRESIDE_DATA")]
    data: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default).
    Run,
    /// Create a one-time privilege key that grants a server group when redeemed.
    Token {
        #[arg(long, default_value = db::ADMIN_GROUP)]
        group: String,
    },
    /// Set the server icon from a PNG, JPEG, WebP or GIF file (at most 512 KB).
    Icon {
        /// Image file. Omit with --clear to remove the icon.
        file: Option<PathBuf>,
        #[arg(long, conflicts_with = "file")]
        clear: bool,
    },
}

/// Shared by every connection.
pub struct Ctx {
    config: RwLock<Config>,
    config_path: PathBuf,
    pub db: Db,
    pub hub: Hub,
    /// Last-post times and flood buckets for text messages, in memory.
    pub slow_mode: slow_mode::SlowMode,
}

impl Ctx {
    pub fn config(&self) -> RwLockReadGuard<'_, Config> {
        self.config.read().unwrap()
    }

    /// Changes the live config, saves it to disk, and returns what clients should now see.
    pub fn update_config(&self, change: impl FnOnce(&mut Config)) -> anyhow::Result<fireside_proto::ServerInfo> {
        let mut config = self.config.write().unwrap();
        let mut next = config.clone();
        change(&mut next);
        next.save(&self.config_path)?;
        *config = next;
        Ok(config.server_info())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        // Plain text under systemd/journald; colours only on a terminal.
        .with_ansi(std::io::stdout().is_terminal())
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    let cli = Cli::parse();
    std::fs::create_dir_all(&cli.data).with_context(|| format!("creating {}", cli.data.display()))?;
    let config_path = cli.data.join("config.toml");
    let mut config = Config::load_or_create(&config_path)?;
    let db = Db::open(&cli.data.join("fireside.db")).await?;

    match cli.command.unwrap_or(Command::Run) {
        Command::Token { group } => {
            let token = db.create_privilege_key(&group).await?;
            println!("Privilege key for group '{group}': {token}");
            Ok(())
        }
        Command::Icon { file, clear } => {
            match (file, clear) {
                (Some(file), _) => {
                    let bytes = std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
                    let hash = fireside_proto::image::validate(&bytes).map_err(anyhow::Error::msg)?;
                    db.put_image(&hash, &bytes).await?;
                    config.icon = Some(fireside_proto::image::to_hex(&hash));
                }
                (None, true) => config.icon = None,
                (None, false) => anyhow::bail!("give an image file, or --clear"),
            }
            config.save(&config_path)?;
            println!("Server icon updated. Restart the server for connected clients to see it.");
            Ok(())
        }
        Command::Run => run(cli.data, config_path, config, db).await,
    }
}

async fn run(data: PathBuf, config_path: PathBuf, config: Config, db: Db) -> anyhow::Result<()> {
    let tls = tls::load_or_create(&data)?;
    let endpoint = quinn::Endpoint::server(tls::quic_server_config(&tls)?, config.bind)
        .with_context(|| format!("binding {}", config.bind))?;

    let invite = format!("fireside://{}?fp={}", config.invite_address(), tls.fingerprint);
    tracing::info!("'{}' listening on udp/{}", config.name, config.bind);
    tracing::info!("invite link: {invite}");
    tracing::info!("{}", config.gifs.describe());
    if config.public_address.trim().is_empty() {
        tracing::info!("set public_address in config.toml so the invite link works for other people");
    }
    if db.needs_admin_key().await? {
        let token = db.create_privilege_key(db::ADMIN_GROUP).await?;
        tracing::warn!("nobody has claimed this server yet. Admin privilege key (use it once): {token}");
    }

    let slow_mode = slow_mode::SlowMode::default();
    slow_mode.set_channels(&db.channels().await?);
    let ctx = Arc::new(Ctx { config: RwLock::new(config), config_path, db, hub: Hub::default(), slow_mode });
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    if let Err(e) = conn::handle(incoming, ctx).await {
                        tracing::debug!("connection ended: {e:#}");
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("shutting down");
                endpoint.close(0u32.into(), b"server shutting down");
                break;
            }
        }
    }
    endpoint.wait_idle().await;
    Ok(())
}
