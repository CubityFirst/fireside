//! Updating the server from a client: an administrator presses Update in Server settings, the
//! server installs the newest release of itself from GitHub (see `fireside_update`) and restarts.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fireside_proto::{ServerMsg, ServerUpdateState};
use fireside_update::{CURRENT_VERSION, SERVER};
use tokio::sync::{Notify, mpsc};

use crate::Ctx;

#[derive(Default)]
pub struct Updater {
    /// An install is under way or done; the server only installs once per run.
    installing: AtomicBool,
    /// Woken once an update is installed, for `run` to restart the server.
    restart: Notify,
}

impl Updater {
    /// Waits until an installed update needs a restart.
    pub async fn restart_requested(&self) {
        self.restart.notified().await
    }
}

/// Checks for a newer server and, with `install`, installs it and asks for a restart. Answers
/// on `tx` with [`ServerMsg::ServerUpdate`]. Runs in the background so the connection carries on.
pub fn request(ctx: &Arc<Ctx>, tx: mpsc::UnboundedSender<ServerMsg>, install: bool) {
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let reply = move |state| {
            let _ = tx.send(ServerMsg::ServerUpdate(state));
        };
        if install && ctx.updater.installing.swap(true, Ordering::SeqCst) {
            reply(ServerUpdateState::Failed { message: "an update is already being installed".into() });
            return;
        }
        let progress = reply.clone();
        let state = tokio::task::spawn_blocking(move || -> anyhow::Result<ServerUpdateState> {
            let current = CURRENT_VERSION.to_owned();
            let Some(release) = fireside_update::check(SERVER)? else {
                return Ok(ServerUpdateState::UpToDate { current });
            };
            if !install {
                return Ok(ServerUpdateState::Available { current, latest: release.version });
            }
            progress(ServerUpdateState::Installing { version: release.version.clone() });
            fireside_update::install(&release)?;
            Ok(ServerUpdateState::Restarting { version: release.version })
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r)
        .unwrap_or_else(|e| {
            tracing::warn!("server update failed: {e:#}");
            ServerUpdateState::Failed { message: format!("{e:#}") }
        });
        let restart = matches!(state, ServerUpdateState::Restarting { .. });
        if install && !restart {
            ctx.updater.installing.store(false, Ordering::SeqCst);
        }
        reply(state);
        if restart {
            ctx.updater.restart.notify_one();
        }
    });
}
