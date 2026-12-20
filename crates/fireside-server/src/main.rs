//! `fireside-server`: a self-hosted Fireside server.
//!
//! ```text
//! fireside-server                      # run, using ./fireside-data
//! fireside-server --data /srv/fireside # run with another data directory
//! fireside-server token --group admin  # mint a one-time privilege key
//! ```

mod config;
mod conn;
mod db;
mod hub;
mod tls;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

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
}

/// Shared by every connection.
pub struct Ctx {
    pub config: Config,
    pub db: Db,
    pub hub: Hub,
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
    let config = Config::load_or_create(&cli.data.join("config.toml"))?;
    let db = Db::open(&cli.data.join("fireside.db")).await?;

    match cli.command.unwrap_or(Command::Run) {
        Command::Token { group } => {
            let token = db.create_privilege_key(&group).await?;
            println!("Privilege key for group '{group}': {token}");
            Ok(())
        }
        Command::Run => run(cli.data, config, db).await,
    }
}

async fn run(data: PathBuf, config: Config, db: Db) -> anyhow::Result<()> {
    let tls = tls::load_or_create(&data)?;
    let endpoint = quinn::Endpoint::server(tls::quic_server_config(&tls)?, config.bind)
        .with_context(|| format!("binding {}", config.bind))?;

    let invite = format!("fireside://{}?fp={}", config.invite_address(), tls.fingerprint);
    tracing::info!("'{}' listening on udp/{}", config.name, config.bind);
    tracing::info!("invite link: {invite}");
    if config.public_address.trim().is_empty() {
        tracing::info!("set public_address in config.toml so the invite link works for other people");
    }
    if db.needs_admin_key().await? {
        let token = db.create_privilege_key(db::ADMIN_GROUP).await?;
        tracing::warn!("nobody has claimed this server yet. Admin privilege key (use it once): {token}");
    }

    let ctx = Arc::new(Ctx { config, db, hub: Hub::default() });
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
