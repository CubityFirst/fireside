//! Updating the server from a client: an administrator presses Update in Server settings, the
//! server installs the newest release of itself from GitHub (see `fireside_update`) and restarts.
//!
//! A server that serves the browser client (`web.site_dir`) updates that too, from the same
//! release, so the app people load in a browser keeps up with the server it talks to. The new
//! build is fetched and unpacked before the server replaces itself, so an update that can't do
//! both does neither.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use fireside_proto::{ServerMsg, ServerUpdateState};
use fireside_update::{CURRENT_VERSION, SERVER};
use tokio::sync::Notify;

use crate::Ctx;
use crate::outbox::Sender;
use crate::web::install as site;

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
pub fn request(ctx: &Arc<Ctx>, tx: Sender, install: bool) {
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
        let site_dir = ctx.site_dir();
        let state = tokio::task::spawn_blocking(move || -> anyhow::Result<ServerUpdateState> {
            let current = CURRENT_VERSION.to_owned();
            let Some(release) = fireside_update::check(SERVER)? else {
                return Ok(ServerUpdateState::UpToDate { current });
            };
            if !install {
                return Ok(ServerUpdateState::Available { current, latest: release.version });
            }
            progress(ServerUpdateState::Installing { version: release.version.clone() });
            install_with(
                site_dir.as_deref(),
                || fireside_update::download_web_app(&release),
                || fireside_update::install(&release),
            )?;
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

/// Installs a release: the server, by `server`, and the browser client into `site` (the folder
/// the server serves it from, if it serves one), from the archive `web_app` fetches.
///
/// The browser client is fetched and unpacked first. If that fails, so does the update, with
/// the server and the site as they were: a server that moved on alone would leave browsers on
/// the old app. Once the server is replaced the update has happened, so a failure to move the
/// new build into place after that is only logged.
fn install_with(
    site: Option<&Path>,
    web_app: impl FnOnce() -> anyhow::Result<Option<Vec<u8>>>,
    server: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let staged = match site {
        None => None,
        Some(dir) if site::is_own_page(dir).with_context(|| format!("reading the page in {}", dir.display()))? => {
            tracing::info!("the page in {} isn't a stock build, so the update leaves it alone", dir.display());
            None
        }
        Some(dir) => {
            let Some(archive) = web_app().context("downloading the browser client")? else {
                anyhow::bail!("this release has no browser client for the site in {}", dir.display());
            };
            Some(
                site::stage(dir, &archive)
                    .with_context(|| format!("updating the browser client in {}", dir.display()))?,
            )
        }
    };
    server()?;
    if let Some(staged) = staged {
        match staged.commit() {
            Ok(()) => tracing::info!("updated the browser client"),
            Err(e) => tracing::warn!("the server is updated but the browser client is not: {e:#}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::web::install::{TempDir, archive};

    /// A page as the web build generates it.
    fn page(version: &str) -> Vec<u8> {
        format!("<!-- generated by rune web-build.sh: delete this line to keep your own edits -->{version}")
            .into_bytes()
    }

    fn build(version: &str) -> Vec<u8> {
        archive(&[("index.html", &page(version)), ("app.js", version.as_bytes())])
    }

    #[test]
    fn an_update_brings_the_browser_client_along() {
        let site = TempDir::new();
        site.write("index.html", &page("old"));
        site.write("app.js", b"old");

        // The server is replaced while the old build is still the one served.
        let server = || {
            assert_eq!(site.read("app.js").as_deref(), Some("old"));
            Ok(())
        };
        install_with(Some(&site.0), || Ok(Some(build("new"))), server).unwrap();
        assert_eq!(site.read("index.html").unwrap().as_bytes(), page("new"));
        assert_eq!(site.read("app.js").as_deref(), Some("new"));
    }

    #[test]
    fn a_browser_client_that_cannot_be_fetched_stops_the_update() {
        let site = TempDir::new();
        site.write("index.html", &page("old"));
        let installed = Cell::new(false);
        let server = || {
            installed.set(true);
            Ok(())
        };

        let err = install_with(Some(&site.0), || anyhow::bail!("checksum mismatch"), server).unwrap_err();
        assert_eq!(format!("{err:#}"), "downloading the browser client: checksum mismatch");
        assert!(!installed.get(), "the server stays as it is");
        assert_eq!(site.read("index.html").unwrap().as_bytes(), page("old"));
    }

    #[test]
    fn a_browser_client_that_cannot_be_unpacked_stops_the_update() {
        let site = TempDir::new();
        site.write("index.html", &page("old"));
        let installed = Cell::new(false);
        let server = || {
            installed.set(true);
            Ok(())
        };

        let not_a_site = archive(&[("app.js", b"new")]);
        let err = install_with(Some(&site.0), || Ok(Some(not_a_site)), server).unwrap_err();
        assert!(format!("{err:#}").contains("updating the browser client in"), "{err:#}");
        assert!(!installed.get(), "the server stays as it is");
        assert_eq!(site.read("index.html").unwrap().as_bytes(), page("old"));
        assert_eq!(site.read("app.js"), None);
    }

    #[test]
    fn a_server_that_cannot_be_replaced_leaves_the_site_alone() {
        let site = TempDir::new();
        site.write("index.html", &page("old"));
        site.write("app.js", b"old");

        let err =
            install_with(Some(&site.0), || Ok(Some(build("new"))), || anyhow::bail!("access denied")).unwrap_err();
        assert_eq!(format!("{err:#}"), "access denied");
        assert_eq!(site.read("index.html").unwrap().as_bytes(), page("old"));
        assert_eq!(site.read("app.js").as_deref(), Some("old"));
        assert!(!site.0.join(".fireside-update").exists(), "the unpacked build is cleared away");
    }

    #[test]
    fn somebodys_own_page_is_left_alone() {
        let site = TempDir::new();
        site.write("index.html", b"<title>My community</title>");
        let installed = Cell::new(false);
        let server = || {
            installed.set(true);
            Ok(())
        };

        install_with(Some(&site.0), || panic!("nothing to fetch for a page that stays"), server).unwrap();
        assert!(installed.get());
        assert_eq!(site.read("index.html").as_deref(), Some("<title>My community</title>"));
    }

    #[test]
    fn a_release_without_a_browser_client_stops_the_update() {
        let site = TempDir::new();
        site.write("index.html", &page("old"));
        let installed = Cell::new(false);
        let server = || {
            installed.set(true);
            Ok(())
        };

        let err = install_with(Some(&site.0), || Ok(None), server).unwrap_err();
        assert!(format!("{err:#}").contains("no browser client"), "{err:#}");
        assert!(!installed.get(), "the server stays as it is");
        assert_eq!(site.read("index.html").unwrap().as_bytes(), page("old"));
    }

    #[test]
    fn a_server_without_a_site_fetches_nothing() {
        let installed = Cell::new(false);
        let server = || {
            installed.set(true);
            Ok(())
        };
        install_with(None, || panic!("no site to update"), server).unwrap();
        assert!(installed.get());
    }
}
