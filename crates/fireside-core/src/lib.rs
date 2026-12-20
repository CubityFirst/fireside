//! Fireside client engine. Owns the identity and every server connection, and runs on its own
//! tokio runtime thread so the UI thread never blocks on the network.
//!
//! The UI talks to it through [`CoreHandle`] (commands in) and an event sink closure (events
//! out). The core knows nothing about the UI toolkit, so it can be driven by tests, a CLI or a
//! headless bot as easily as by the Rune app.

mod conn;
mod images;
pub mod invite;
pub mod store;
mod tls;
pub mod update;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use fireside_identity::{Identity, SearchProgress};
use fireside_proto::{Channel, ClientMsg, ImageHash, RejectReason, ServerInfo, ServerMsg, SessionId, UserInfo};
use tokio::sync::mpsc;

pub use fireside_identity::{DEFAULT_SECURITY_LEVEL, Uid};

use crate::images::Images;
use crate::store::{Paths, Profile};

/// The app's identifier for a saved server (its bookmark id).
pub type ServerId = u64;

/// How often to look for a new release when automatic checks are on.
const UPDATE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How often a running identity search reports progress.
const IMPROVE_REPORT_INTERVAL: Duration = Duration::from_millis(500);

/// What the UI needs to show about the local identity. Never includes the secret key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySummary {
    pub uid: String,
    pub nickname: String,
    pub security_level: u8,
    pub avatar: Option<ImageHash>,
}

impl IdentitySummary {
    pub fn of(identity: &Identity, avatar: Option<ImageHash>) -> Self {
        Self {
            uid: identity.uid().to_string(),
            nickname: identity.nickname.clone(),
            security_level: identity.security_level(),
            avatar,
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
    /// Raises the identity's security level to `target` in the background, on all but one CPU
    /// core, until it gets there or [`Command::StopImproving`].
    ImproveIdentity {
        target: u8,
    },
    StopImproving,
    /// Changes the nickname everywhere, including servers you're connected to.
    SetNickname(String),
    /// Sets (or with `None` clears) the profile picture everywhere. PNG, JPEG, WebP or GIF, at
    /// most 512 KB.
    SetAvatar(Option<Vec<u8>>),
    /// Validates and caches an image (e.g. a new server icon) so servers can ask for it. The
    /// UI computes the hash itself with `fireside_proto::image::validate`.
    StoreImage(Vec<u8>),
    /// Mute and deafen apply to every server at once, like Discord.
    SetVoiceState {
        self_mute: bool,
        self_deaf: bool,
    },
    /// Looks for a newer release on GitHub. Automatic checks (`manual: false`) stay quiet unless
    /// they find something.
    CheckForUpdate {
        manual: bool,
    },
    /// Turns the hourly update check on or off.
    SetAutoUpdateCheck(bool),
    /// Downloads and installs the release found by the last check.
    InstallUpdate,
}

#[derive(Debug, Clone)]
pub enum Event {
    Identity(IdentitySummary),
    Server {
        server: ServerId,
        event: ServerEvent,
    },
    Update(UpdateEvent),
    Improve(ImproveEvent),
    /// Image bytes are available for `hash` (an avatar or server icon). Sent once per hash.
    ImageReady {
        hash: ImageHash,
        bytes: Arc<[u8]>,
    },
    /// Something the user asked for failed, outside any one server.
    Error(String),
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

#[derive(Debug, Clone, PartialEq)]
pub enum ImproveEvent {
    Progress {
        level: u8,
        target: u8,
        /// Counters tried in this run.
        tried: u64,
        /// Hashes per second.
        rate: f64,
        /// Expected seconds until the target is reached. Each try is independent, so this
        /// doesn't shrink as time passes; it's an average, not a countdown.
        expected_secs: Option<f64>,
    },
    /// Stopped, either because the target was reached or because it was cancelled.
    Finished { level: u8, reached: bool },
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
    /// Someone in your voice channel started or stopped transmitting.
    Speaking {
        session: SessionId,
        speaking: bool,
    },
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

pub struct CoreConfig {
    pub identity: Identity,
    pub paths: Paths,
    pub auto_update_check: bool,
    /// Initial mute and deafen, sent to each server after connecting.
    pub self_mute: bool,
    pub self_deaf: bool,
}

/// State connections read while they run.
pub(crate) struct Shared {
    pub identity: RwLock<Identity>,
    pub profile: Mutex<Profile>,
    /// `(self_mute, self_deaf)`.
    pub voice: RwLock<(bool, bool)>,
    pub images: Images,
    pub paths: Paths,
    pub sink: Sink,
}

impl Shared {
    pub fn summary(&self) -> IdentitySummary {
        let avatar = self.profile.lock().unwrap().avatar_hash();
        IdentitySummary::of(&self.identity.read().unwrap(), avatar)
    }

    /// The `SetProfile` message matching the current identity and avatar.
    pub fn profile_msg(&self) -> ClientMsg {
        let avatar = self.profile.lock().unwrap().avatar_hash();
        ClientMsg::SetProfile { nickname: self.identity.read().unwrap().nickname.clone(), avatar }
    }

    fn save_identity(&self, identity: &Identity) {
        if let Err(e) = identity.save(&self.paths.identity()) {
            tracing::error!("saving identity: {e}");
        }
    }

    fn save_profile(&self, profile: &Profile) {
        if let Err(e) = profile.save(&self.paths.profile()) {
            tracing::error!("saving profile: {e:#}");
        }
    }
}

/// Starts the core on a background thread.
pub fn start(config: CoreConfig, sink: impl Fn(Event) + Send + Sync + 'static) -> CoreHandle {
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
            runtime.block_on(run(config, sink, rx));
        })
        .expect("spawn core thread");
    CoreHandle { tx }
}

async fn run(config: CoreConfig, sink: Sink, mut rx: mpsc::UnboundedReceiver<Command>) {
    let profile = Profile::load(&config.paths.profile()).unwrap_or_else(|e| {
        tracing::warn!("ignoring unreadable profile: {e:#}");
        Profile::default()
    });
    let avatar = profile.avatar_hash();
    let shared = Arc::new(Shared {
        identity: RwLock::new(config.identity),
        voice: RwLock::new((config.self_mute, config.self_deaf)),
        images: Images::new(store::ImageStore::new(config.paths.images()), sink.clone()),
        profile: Mutex::new(profile),
        paths: config.paths,
        sink: sink.clone(),
    });
    if let Some(avatar) = avatar {
        shared.images.announce_local(avatar);
    }
    sink(Event::Identity(shared.summary()));

    let mut connections: HashMap<ServerId, conn::Handle> = HashMap::new();
    let available: Arc<Mutex<Option<update::Release>>> = Arc::default();
    let installed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut auto_update = config.auto_update_check;
    let improving: Arc<Mutex<Option<Arc<SearchProgress>>>> = Arc::default();
    // The UI runs the startup check itself; the ticker covers every hour after that.
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + UPDATE_INTERVAL, UPDATE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let command = tokio::select! {
            command = rx.recv() => match command {
                Some(command) => command,
                None => break,
            },
            _ = ticker.tick() => {
                if !auto_update || installed.load(Ordering::Relaxed) {
                    continue;
                }
                Command::CheckForUpdate { manual: false }
            }
        };
        match command {
            Command::Connect { server, address, fingerprint, privilege_key } => {
                if let Some(old) = connections.remove(&server) {
                    old.close();
                }
                let params = conn::Params { server, address, fingerprint, privilege_key };
                connections.insert(server, conn::spawn(params, shared.clone()));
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
            Command::ImproveIdentity { target } => start_improving(&shared, &improving, target),
            Command::StopImproving => {
                if let Some(progress) = improving.lock().unwrap().as_ref() {
                    progress.stop.store(true, Ordering::Relaxed);
                }
            }
            Command::SetNickname(nickname) => {
                let Some(nickname) = fireside_proto::clean_nickname(&nickname) else { continue };
                {
                    let mut identity = shared.identity.write().unwrap();
                    identity.nickname = nickname;
                    shared.save_identity(&identity);
                }
                sink(Event::Identity(shared.summary()));
                broadcast(&connections, shared.profile_msg());
            }
            Command::SetAvatar(bytes) => {
                let hash = match bytes.map(|b| shared.images.store_local(&b)).transpose() {
                    Ok(hash) => hash,
                    Err(e) => {
                        sink(Event::Error(format!("couldn't use that picture: {e:#}")));
                        continue;
                    }
                };
                {
                    let mut profile = shared.profile.lock().unwrap();
                    profile.avatar = hash.as_ref().map(fireside_proto::image::to_hex);
                    shared.save_profile(&profile);
                }
                sink(Event::Identity(shared.summary()));
                broadcast(&connections, shared.profile_msg());
            }
            Command::StoreImage(bytes) => {
                if let Err(e) = shared.images.store_local(&bytes) {
                    sink(Event::Error(format!("couldn't use that picture: {e:#}")));
                }
            }
            Command::SetVoiceState { self_mute, self_deaf } => {
                *shared.voice.write().unwrap() = (self_mute, self_deaf);
                broadcast(&connections, ClientMsg::SetVoiceState { self_mute, self_deaf });
            }
            Command::SetAutoUpdateCheck(on) => auto_update = on,
            Command::CheckForUpdate { manual } => {
                let (sink, available) = (sink.clone(), available.clone());
                if manual {
                    sink(Event::Update(UpdateEvent::Checking));
                }
                tokio::task::spawn_blocking(move || {
                    let event = match update::check() {
                        Ok(Some(release)) => {
                            let event = UpdateEvent::Available {
                                version: release.version.clone(),
                                page_url: release.page_url.clone(),
                            };
                            *available.lock().unwrap() = Some(release);
                            Some(event)
                        }
                        Ok(None) => manual.then_some(UpdateEvent::UpToDate),
                        Err(e) => {
                            tracing::info!("update check failed: {e:#}");
                            manual.then(|| UpdateEvent::Failed(format!("{e:#}")))
                        }
                    };
                    if let Some(event) = event {
                        sink(Event::Update(event));
                    }
                });
            }
            Command::InstallUpdate => {
                let Some(release) = available.lock().unwrap().clone() else { continue };
                let (sink, installed) = (sink.clone(), installed.clone());
                sink(Event::Update(UpdateEvent::Installing { version: release.version.clone() }));
                tokio::task::spawn_blocking(move || {
                    let event = match update::install(&release) {
                        Ok(()) => {
                            installed.store(true, Ordering::Relaxed);
                            UpdateEvent::Installed { version: release.version.clone() }
                        }
                        Err(e) => UpdateEvent::Failed(format!("{e:#}")),
                    };
                    sink(Event::Update(event));
                });
            }
        }
    }
    if let Some(progress) = improving.lock().unwrap().as_ref() {
        progress.stop.store(true, Ordering::Relaxed);
    }
    for (_, c) in connections {
        c.close();
    }
}

fn broadcast(connections: &HashMap<ServerId, conn::Handle>, msg: ClientMsg) {
    for c in connections.values() {
        c.send(msg.clone());
    }
}

/// Runs the multi-threaded identity search, saving each improvement as it's found and
/// reporting progress twice a second.
fn start_improving(shared: &Arc<Shared>, slot: &Arc<Mutex<Option<Arc<SearchProgress>>>>, target: u8) {
    let target = target.min(64);
    let progress = {
        let mut slot = slot.lock().unwrap();
        if slot.is_some() {
            return; // Already running.
        }
        let progress = Arc::new(SearchProgress::default());
        *slot = Some(progress.clone());
        progress
    };
    let (public_key, best) = {
        let id = shared.identity.read().unwrap();
        (id.public_key(), (id.security_level(), id.counter()))
    };
    let from = shared.profile.lock().unwrap().search_from.max(best.1.saturating_add(1));
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1));
    let started = Instant::now();

    let search = tokio::task::spawn_blocking({
        let (shared, progress) = (shared.clone(), progress.clone());
        move || {
            fireside_identity::search(&public_key, best, from, target, threads, &progress, |_, counter| {
                let mut identity = shared.identity.write().unwrap();
                // Only keep it if the identity wasn't swapped meanwhile.
                if identity.public_key() == public_key && identity.adopt_counter(counter) {
                    shared.save_identity(&identity);
                    drop(identity);
                    (shared.sink)(Event::Identity(shared.summary()));
                }
            })
        }
    });

    let (shared, slot) = (shared.clone(), slot.clone());
    tokio::spawn(async move {
        let report = |level: u8| {
            let tried = progress.tried.load(Ordering::Relaxed);
            let secs = started.elapsed().as_secs_f64();
            let rate = if secs > 0.0 { tried as f64 / secs } else { 0.0 };
            let expected_secs = (rate > 0.0 && level < target).then(|| 2f64.powi(target as i32) / rate);
            (shared.sink)(Event::Improve(ImproveEvent::Progress { level, target, tried, rate, expected_secs }));
        };
        report(best.0);
        let mut search = search;
        let mut tick = tokio::time::interval(IMPROVE_REPORT_INTERVAL);
        let outcome = loop {
            tokio::select! {
                outcome = &mut search => break outcome,
                _ = tick.tick() => report(shared.identity.read().unwrap().security_level()),
            }
        };
        *slot.lock().unwrap() = None;
        let level = shared.identity.read().unwrap().security_level();
        if let Ok(outcome) = outcome {
            let mut profile = shared.profile.lock().unwrap();
            profile.search_from = outcome.resume_from;
            shared.save_profile(&profile);
        }
        (shared.sink)(Event::Improve(ImproveEvent::Finished { level, reached: level >= target }));
    });
}
