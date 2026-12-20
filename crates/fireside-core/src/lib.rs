//! Fireside client engine. Owns the identity and every server connection, and runs on its own
//! tokio runtime thread so the UI thread never blocks on the network.
//!
//! The UI talks to it through [`CoreHandle`] (commands in) and an event sink closure (events
//! out). The core knows nothing about the UI toolkit, so it can be driven by tests, a CLI or a
//! headless bot as easily as by the Rune app.

mod conn;
pub mod invite;
pub mod store;
mod tls;
pub mod update;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use fireside_identity::Identity;
use fireside_proto::{Channel, ClientMsg, RejectReason, ServerInfo, ServerMsg, SessionId, UserInfo};
use tokio::sync::mpsc;

pub use fireside_identity::{DEFAULT_SECURITY_LEVEL, Uid};

/// The app's identifier for a saved server (its bookmark id).
pub type ServerId = u64;

/// What the UI needs to show about the local identity. Never includes the secret key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySummary {
    pub uid: String,
    pub nickname: String,
    pub security_level: u8,
}

impl IdentitySummary {
    pub fn of(identity: &Identity) -> Self {
        Self {
            uid: identity.uid().to_string(),
            nickname: identity.nickname.clone(),
            security_level: identity.security_level(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Command {
    Connect {
        server: ServerId,
        address: String,
        fingerprint: Option<String>,
        privilege_key: Option<String>,
    },
    Disconnect {
        server: ServerId,
    },
    /// Sends a control message on an established connection.
    Send {
        server: ServerId,
        msg: ClientMsg,
    },
    /// Raises the identity's security level in the background (CPU-bound proof of work).
    ImproveIdentity {
        target: u8,
    },
    SetNickname(String),
    /// Looks for a newer release on GitHub.
    CheckForUpdate,
    /// Downloads and installs the release found by the last check.
    InstallUpdate,
}

#[derive(Debug, Clone)]
pub enum Event {
    Identity(IdentitySummary),
    Server { server: ServerId, event: ServerEvent },
    Update(UpdateEvent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateEvent {
    Checking,
    UpToDate,
    Available {
        version: String,
        page_url: String,
    },
    Installing {
        version: String,
    },
    /// Installed; takes effect after [`update::restart`].
    Installed {
        version: String,
    },
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum ServerEvent {
    Connecting,
    Connected {
        session: SessionId,
        info: ServerInfo,
        groups: Vec<String>,
        channels: Vec<Channel>,
        users: Vec<UserInfo>,
    },
    /// No fingerprint was pinned, so this one was trusted on first use. Save it.
    FingerprintLearned(String),
    Message(ServerMsg),
    Rejected(RejectReason),
    Disconnected {
        reason: String,
    },
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// Cheap to clone; sending never blocks.
#[derive(Clone)]
pub struct CoreHandle {
    tx: mpsc::UnboundedSender<Command>,
}

impl CoreHandle {
    pub fn send(&self, command: Command) {
        // Only fails after the core thread has exited, i.e. during shutdown.
        let _ = self.tx.send(command);
    }
}

/// Starts the core on a background thread.
pub fn start(identity: Identity, identity_path: PathBuf, sink: impl Fn(Event) + Send + Sync + 'static) -> CoreHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let sink: Sink = Arc::new(sink);
    std::thread::Builder::new()
        .name("fireside-core".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("fireside-net")
                .enable_all()
                .build()
                .expect("tokio runtime");
            runtime.block_on(run(identity, identity_path, sink, rx));
        })
        .expect("spawn core thread");
    CoreHandle { tx }
}

async fn run(identity: Identity, identity_path: PathBuf, sink: Sink, mut rx: mpsc::UnboundedReceiver<Command>) {
    let identity = Arc::new(RwLock::new(identity));
    let mut connections: HashMap<ServerId, conn::Handle> = HashMap::new();
    let available: Arc<std::sync::Mutex<Option<update::Release>>> = Arc::default();
    while let Some(command) = rx.recv().await {
        match command {
            Command::Connect { server, address, fingerprint, privilege_key } => {
                if let Some(old) = connections.remove(&server) {
                    old.close();
                }
                let params = conn::Params { server, address, fingerprint, privilege_key };
                connections.insert(server, conn::spawn(params, identity.clone(), sink.clone()));
            }
            Command::Disconnect { server } => {
                if let Some(old) = connections.remove(&server) {
                    old.close();
                }
            }
            Command::Send { server, msg } => {
                if let Some(c) = connections.get(&server) {
                    c.send(msg);
                }
            }
            Command::ImproveIdentity { target } => {
                let (identity, sink, path) = (identity.clone(), sink.clone(), identity_path.clone());
                tokio::task::spawn_blocking(move || {
                    let mut work = identity.read().unwrap().clone();
                    work.improve_to(target, &AtomicBool::new(false));
                    let mut current = identity.write().unwrap();
                    // Only keep the result if the identity wasn't swapped meanwhile.
                    if current.uid() == work.uid() && work.security_level() > current.security_level() {
                        work.nickname = current.nickname.clone();
                        *current = work;
                        if let Err(e) = current.save(&path) {
                            tracing::error!("saving identity: {e}");
                        }
                    }
                    sink(Event::Identity(IdentitySummary::of(&current)));
                });
            }
            Command::CheckForUpdate => {
                let (sink, available) = (sink.clone(), available.clone());
                sink(Event::Update(UpdateEvent::Checking));
                tokio::task::spawn_blocking(move || {
                    let event = match update::check() {
                        Ok(Some(release)) => {
                            let event = UpdateEvent::Available {
                                version: release.version.clone(),
                                page_url: release.page_url.clone(),
                            };
                            *available.lock().unwrap() = Some(release);
                            event
                        }
                        Ok(None) => UpdateEvent::UpToDate,
                        Err(e) => UpdateEvent::Failed(format!("{e:#}")),
                    };
                    sink(Event::Update(event));
                });
            }
            Command::InstallUpdate => {
                let Some(release) = available.lock().unwrap().clone() else { continue };
                let sink = sink.clone();
                sink(Event::Update(UpdateEvent::Installing { version: release.version.clone() }));
                tokio::task::spawn_blocking(move || {
                    let event = match update::install(&release) {
                        Ok(()) => UpdateEvent::Installed { version: release.version.clone() },
                        Err(e) => UpdateEvent::Failed(format!("{e:#}")),
                    };
                    sink(Event::Update(event));
                });
            }
            Command::SetNickname(nickname) => {
                let Some(nickname) = fireside_proto::clean_nickname(&nickname) else { continue };
                let mut current = identity.write().unwrap();
                current.nickname = nickname;
                if let Err(e) = current.save(&identity_path) {
                    tracing::error!("saving identity: {e}");
                }
                sink(Event::Identity(IdentitySummary::of(&current)));
            }
        }
    }
    for (_, c) in connections {
        c.close();
    }
}
