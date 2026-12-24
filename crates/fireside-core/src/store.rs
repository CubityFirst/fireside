//! On-disk client state: the identity, profile, settings, server list and image cache.
//!
//! Lives in the platform config directory (e.g. `%APPDATA%\Fireside` on Windows). Set
//! `FIRESIDE_HOME` to use another directory, e.g. to run two clients with different identities
//! on one machine. In the browser it's the site's `localStorage` (see [`crate::fs`]), except the
//! image cache.

use std::path::{Path, PathBuf};

use anyhow::Context;
use fireside_audio::NoiseSuppression;
use fireside_identity::backup::Backup;
use fireside_identity::{Identity, Uid};
use fireside_proto::{ImageHash, image};
use serde::{Deserialize, Serialize};

use crate::fs;

#[derive(Debug, Clone)]
pub struct Paths {
    pub dir: PathBuf,
}

impl Paths {
    /// In the browser, a fixed root inside the site's storage.
    #[cfg(web)]
    pub fn locate() -> anyhow::Result<Self> {
        Ok(Self { dir: PathBuf::from("/fireside") })
    }

    #[cfg(not(web))]
    pub fn locate() -> anyhow::Result<Self> {
        if let Some(dir) = std::env::var_os("FIRESIDE_HOME") {
            return Ok(Self { dir: PathBuf::from(dir) });
        }
        let dirs = directories::ProjectDirs::from("", "", "Fireside").context("no home directory")?;
        Ok(Self { dir: dirs.config_dir().to_path_buf() })
    }

    /// The identity in use. Other tools (the dev launcher, `gpu-identity`) read and write this
    /// file too, so it always holds the active identity; the rest wait in [`Paths::saved`].
    pub fn identity(&self) -> PathBuf {
        self.dir.join("identity.toml")
    }

    /// Identities you've kept but aren't using: one directory each, holding its
    /// `identity.toml` and `profile.toml`.
    pub fn saved(&self) -> PathBuf {
        self.dir.join("identities")
    }

    /// Where the saved identity with this UID lives. Named by the UID's hex bytes, since
    /// base64url UIDs differ only by case on case-insensitive file systems.
    fn saved_dir(&self, uid: Uid) -> PathBuf {
        self.saved().join(uid_hex(uid))
    }

    pub fn servers(&self) -> PathBuf {
        self.dir.join("servers.toml")
    }

    /// Owned by the core: avatar and identity search position.
    pub fn profile(&self) -> PathBuf {
        self.dir.join("profile.toml")
    }

    /// Owned by the UI: preferences.
    pub fn settings(&self) -> PathBuf {
        self.dir.join("settings.toml")
    }

    /// Avatars and server icons, one file per SHA-256.
    pub fn images(&self) -> PathBuf {
        self.dir.join("images")
    }

    /// Soundboard clips, one file per SHA-256.
    pub fn sounds(&self) -> PathBuf {
        self.dir.join("sounds")
    }

    /// Direct message history of the identity with this UID, one file per conversation.
    pub fn dms(&self, uid: Uid) -> PathBuf {
        self.dir.join("dms").join(uid_hex(uid))
    }

    /// The sealed copy of the identity with this UID that its servers have too, if it has a
    /// recovery code (see `fireside_identity::backup`).
    pub fn backup(&self, uid: Uid) -> PathBuf {
        self.dir.join("backups").join(format!("{}.txt", uid_hex(uid)))
    }

    /// Notification settings, one file per identity (see [`crate::notifications`]).
    pub fn notifications_dir(&self) -> PathBuf {
        self.dir.join("notifications")
    }

    /// The notification settings of the identity with this UID.
    pub fn notifications(&self, uid: Uid) -> PathBuf {
        self.notifications_dir().join(format!("{}.toml", uid_hex(uid)))
    }
}

/// A UID as a file name: its hex bytes, since base64url UIDs differ only by case on
/// case-insensitive file systems.
fn uid_hex(uid: Uid) -> String {
    uid.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// DMs used to sit directly in `dms/`, from before you could have more than one identity. They
/// belong to the identity that was in use, which is still the active one the first time this runs.
pub fn migrate_dms(paths: &Paths, active: Uid) {
    let into = paths.dms(active);
    for path in fs::entries(&paths.dir.join("dms")) {
        if fs::is_file(&path) && path.extension().is_some_and(|e| e == "toml") {
            let moved = fs::create_dir_all(&into)
                .and_then(|()| fs::rename(&path, &into.join(path.file_name().unwrap_or_default())));
            if let Err(e) = moved {
                tracing::warn!("moving {} into {}: {e}", path.display(), into.display());
            }
        }
    }
}

/// Writes `text` to `path` via a temporary file, so a crash never leaves half a file.
pub(crate) fn write_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    fs::write_atomic(path, text.as_bytes()).with_context(|| format!("writing {}", path.display()))
}

fn load_toml<T: serde::de::DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    if !fs::exists(path) {
        return Ok(T::default());
    }
    let text = fs::read_to_string(path)?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// What the core remembers about the local user besides the identity itself.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Profile {
    /// SHA-256 (hex) of the profile picture in the image cache.
    pub avatar: Option<String>,
    /// Next counter the identity search tries, so stopping and restarting doesn't redo work.
    pub search_from: u64,
    /// Bio, links and banner colour for the profile card. Last, because TOML tables follow
    /// plain values.
    pub card: fireside_proto::UserProfile,
}

impl Profile {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        load_toml(path)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_atomic(path, &toml::to_string_pretty(self)?)
    }

    pub fn avatar_hash(&self) -> Option<ImageHash> {
        self.avatar.as_deref().and_then(image::from_hex)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VoiceMode {
    /// Transmit when the microphone level crosses a threshold.
    #[default]
    VoiceActivity,
    /// Transmit only while a key is held.
    PushToTalk,
}

/// How this client treats one person, whatever server they're on. Keyed by UID.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(default)]
pub struct LocalUser {
    pub muted: bool,
    /// Playback volume, 0.0 to 2.0.
    pub volume: f32,
}

impl Default for LocalUser {
    fn default() -> Self {
        Self { muted: false, volume: 1.0 }
    }
}

/// User preferences, edited on the settings page.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Check GitHub for a new release at startup and every hour.
    pub auto_update_check: bool,
    pub voice_mode: VoiceMode,
    /// Keybinds, as chords in accelerator form (e.g. `"f8"`, `"ctrl+alt+v"`), or `None` for
    /// unbound. They're global shortcuts, which take their key from every app, so each needs
    /// Ctrl, Alt or Super unless it's an F key.
    pub push_to_talk_key: Option<String>,
    /// Hold to mute (voice activity mode).
    pub push_to_mute_key: Option<String>,
    /// Hold to deafen.
    pub push_to_deafen_key: Option<String>,
    pub toggle_mute_key: Option<String>,
    pub toggle_deafen_key: Option<String>,
    /// Voice activity threshold in dBFS (-80 to 0). Lower is more sensitive.
    pub voice_activity_threshold: f32,
    /// Identity security level the improve button aims for.
    pub target_security_level: u8,
    pub self_mute: bool,
    pub self_deaf: bool,
    /// Microphone device name; `None` is the system default.
    pub input_device: Option<String>,
    /// Speaker device name; `None` is the default communications device (Windows), else the
    /// system default.
    pub output_device: Option<String>,
    /// Microphone volume, 0.0 to 2.0.
    pub input_volume: f32,
    /// Speaker volume, 0.0 to 2.0.
    pub output_volume: f32,
    /// Take what the speakers play out of the microphone. In browsers, by the browser.
    pub echo_cancellation: bool,
    /// Take background noise out of the microphone. In browsers, by the browser.
    pub noise_suppression: bool,
    /// Take out more of it, with more work: see [`Self::noise_suppression_level`]. Not in browsers.
    pub strong_noise_suppression: bool,
    /// Let the graphics card encode the video you send, where it can.
    pub hardware_encoding: bool,
    /// Let it decode the video you watch.
    pub hardware_decoding: bool,
    pub local_users: std::collections::BTreeMap<String, LocalUser>,
    /// The same for the sound of what each person shares, apart from their voice.
    pub stream_volumes: std::collections::BTreeMap<String, LocalUser>,
    /// Load images linked in chat automatically. Off by default: fetching a link shows its host
    /// your IP address. When off, each image is a placeholder that loads on click.
    pub show_link_images: bool,
    /// Play a chime when a message alerts you: a mention, unless [`crate::notifications`] says
    /// otherwise.
    pub mention_sound: bool,
    /// Flash the taskbar button when one does while the window is in the background.
    pub mention_flash: bool,
    /// Show the member list beside a server's chat. Toggled from the chat header.
    pub show_members: bool,
    /// Emoji put in the composer lately, newest first, for the picker's first tab.
    pub recent_emoji: Vec<SavedEmoji>,
    /// Emoji marked as favourites in the picker, in the order they were added.
    pub favourite_emoji: Vec<SavedEmoji>,
    /// The browser asked what to call you (it has no account name to start from), so it
    /// doesn't ask again.
    pub asked_nickname: bool,
}

/// An emoji kept in [`Settings`]: a standard one, or one of a server's own.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(default)]
pub struct SavedEmoji {
    /// The emoji itself, or a server emoji's name (as it was when saved).
    pub emoji: String,
    /// For a server's own emoji, the [`Bookmark::id`] of that server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<u64>,
    /// For a server's own emoji, its id there (0 from servers that don't give ids).
    #[serde(skip_serializing_if = "is_zero")]
    pub id: fireside_proto::EmojiId,
}

fn is_zero(id: &fireside_proto::EmojiId) -> bool {
    *id == 0
}

impl Settings {
    pub fn noise_suppression_level(&self) -> NoiseSuppression {
        match (self.noise_suppression, self.strong_noise_suppression) {
            (false, _) => NoiseSuppression::Off,
            (true, false) => NoiseSuppression::Standard,
            (true, true) => NoiseSuppression::Strong,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_update_check: true,
            voice_mode: VoiceMode::VoiceActivity,
            push_to_talk_key: Some("f8".into()),
            push_to_mute_key: None,
            push_to_deafen_key: None,
            toggle_mute_key: None,
            toggle_deafen_key: None,
            voice_activity_threshold: -50.0,
            target_security_level: 24,
            self_mute: false,
            self_deaf: false,
            input_device: None,
            output_device: None,
            input_volume: 1.0,
            output_volume: 1.0,
            echo_cancellation: true,
            noise_suppression: true,
            strong_noise_suppression: false,
            hardware_encoding: true,
            hardware_decoding: true,
            local_users: Default::default(),
            stream_volumes: Default::default(),
            show_link_images: false,
            mention_sound: true,
            mention_flash: true,
            show_members: true,
            recent_emoji: Vec::new(),
            favourite_emoji: Vec::new(),
            asked_nickname: false,
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        load_toml(path)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_atomic(path, &toml::to_string_pretty(self)?)
    }

    pub fn local_user(&self, uid: &str) -> LocalUser {
        self.local_users.get(uid).copied().unwrap_or_default()
    }

    /// Your volume for the sound of what `uid` shares.
    pub fn stream_volume(&self, uid: &str) -> LocalUser {
        self.stream_volumes.get(uid).copied().unwrap_or_default()
    }
}

/// Most the image cache keeps: on disk, or in the browser in memory.
#[cfg(not(web))]
pub const IMAGE_CACHE_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(web)]
pub const IMAGE_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// The least a cached file counts for, however small: about what it takes on disk. So the limit
/// also bounds how many files there can be.
#[cfg(not(web))]
const MIN_FILE_COST: u64 = 4096;

/// Content-addressed image cache on disk, at most [`IMAGE_CACHE_BYTES`] of it. Also keeps
/// soundboard clips ([`ImageStore::sounds`]), with no limit.
///
/// Once it's larger than that, the files unused for longest are deleted until it's an eighth
/// under, so the next image doesn't set it off again. Anything a server sent can be fetched
/// again. What can't be is never deleted: pictures you picked yourself, and those of the people
/// you've messaged (see [`ImageStore::keep`]).
///
/// In the browser, images other servers send are only kept in memory, oldest dropped first:
/// they'd soon fill the site's few megabytes of `localStorage`, and servers send them again after
/// a reload. Pictures you picked yourself ([`ImageStore::put_local`]) are saved, since a server
/// may ask for them.
#[derive(Debug, Clone)]
pub struct ImageStore {
    dir: PathBuf,
    /// Says whether bytes are acceptable, and their hash.
    check: fn(&[u8]) -> Result<ImageHash, &'static str>,
    max_bytes: u64,
    state: std::sync::Arc<std::sync::Mutex<ImageStoreState>>,
}

#[derive(Debug, Default)]
struct ImageStoreState {
    /// Never deleted to make room.
    #[cfg(not(web))]
    kept: std::collections::HashSet<ImageHash>,
    /// How much is on disk, once it's been counted.
    #[cfg(not(web))]
    bytes: Option<u64>,
    #[cfg(web)]
    memory: std::collections::HashMap<ImageHash, Vec<u8>>,
    /// `memory`'s hashes, oldest first.
    #[cfg(web)]
    order: std::collections::VecDeque<ImageHash>,
    #[cfg(web)]
    bytes: u64,
}

impl ImageStore {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_limit(dir, IMAGE_CACHE_BYTES)
    }

    /// A cache that keeps at most `max_bytes`.
    pub fn with_limit(dir: PathBuf, max_bytes: u64) -> Self {
        Self { dir, check: image::validate, max_bytes, state: Default::default() }
    }

    /// A cache of soundboard clips (see [`fireside_proto::sound`]) rather than images. It has no
    /// limit: a clip that was deleted wouldn't be fetched again when someone played it, only
    /// when its server next listed it.
    pub fn sounds(dir: PathBuf) -> Self {
        Self { check: fireside_proto::sound::validate, ..Self::with_limit(dir, u64::MAX) }
    }

    fn path(&self, hash: &ImageHash) -> PathBuf {
        self.dir.join(image::to_hex(hash))
    }

    /// The bytes for `hash`, if cached, intact and still something either side would accept
    /// (the limits may be tighter than when it was cached). Counts as using it.
    pub fn get(&self, hash: &ImageHash) -> Option<Vec<u8>> {
        #[cfg(web)]
        if let Some(bytes) = self.state.lock().unwrap().memory.get(hash) {
            return Some(bytes.clone());
        }
        let path = self.path(hash);
        let bytes = fs::read(&path).ok()?;
        if (self.check)(&bytes) != Ok(*hash) {
            return None;
        }
        // Best effort: a file that can't be marked is only deleted sooner than it might be.
        #[cfg(not(web))]
        let _ = fs::touch(&path);
        Some(bytes)
    }

    pub fn contains(&self, hash: &ImageHash) -> bool {
        #[cfg(web)]
        if self.state.lock().unwrap().memory.contains_key(hash) {
            return true;
        }
        fs::exists(&self.path(hash))
    }

    /// Never deletes `hash` to make room, from now until the app closes: an image no server
    /// could be asked for again.
    pub fn keep(&self, hash: ImageHash) {
        #[cfg(not(web))]
        self.state.lock().unwrap().kept.insert(hash);
        // In the browser only pictures you picked are saved, and those are never deleted.
        #[cfg(web)]
        let _ = hash;
    }

    /// Validates and caches an image from a server. Returns its hash.
    pub fn put(&self, bytes: &[u8]) -> anyhow::Result<ImageHash> {
        let hash = (self.check)(bytes).map_err(anyhow::Error::msg)?;
        #[cfg(web)]
        {
            let mut state = self.state.lock().unwrap();
            if state.memory.insert(hash, bytes.to_vec()).is_none() {
                state.order.push_back(hash);
                state.bytes += bytes.len() as u64;
            }
            while state.bytes > self.max_bytes {
                let Some(old) = state.order.pop_front() else { break };
                if let Some(dropped) = state.memory.remove(&old) {
                    state.bytes -= dropped.len() as u64;
                }
            }
        }
        #[cfg(not(web))]
        self.write(&hash, bytes)?;
        Ok(hash)
    }

    /// Validates and stores a picture the user picked, which is kept in the browser too, and
    /// never deleted to make room while the app runs.
    pub fn put_local(&self, bytes: &[u8]) -> anyhow::Result<ImageHash> {
        let hash = (self.check)(bytes).map_err(anyhow::Error::msg)?;
        self.keep(hash);
        #[cfg(web)]
        {
            let path = self.path(&hash);
            if !fs::exists(&path) {
                fs::write_atomic(&path, bytes)?;
            }
        }
        #[cfg(not(web))]
        self.write(&hash, bytes)?;
        Ok(hash)
    }

    /// Writes an image that isn't cached yet, then makes room if the cache has outgrown its
    /// limit. One at a time, so each is counted once and none is deleted half written.
    #[cfg(not(web))]
    fn write(&self, hash: &ImageHash, bytes: &[u8]) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        let path = self.path(hash);
        if fs::exists(&path) {
            return Ok(());
        }
        fs::write_atomic(&path, bytes)?;
        // Counted from the files the first time, which includes this one.
        let total = match state.bytes {
            Some(counted) => counted + (bytes.len() as u64).max(MIN_FILE_COST),
            None => self.files().iter().map(|f| f.cost).sum(),
        };
        state.bytes = Some(if total > self.max_bytes { self.prune(&state.kept) } else { total });
        Ok(())
    }

    /// Every file in the cache.
    #[cfg(not(web))]
    fn files(&self) -> Vec<CachedFile> {
        fs::entries(&self.dir)
            .into_iter()
            .filter(|path| fs::is_file(path))
            .filter_map(|path| {
                let (len, used) = fs::size_and_age(&path).ok()?;
                Some(CachedFile { used, cost: len.max(MIN_FILE_COST), path })
            })
            .collect()
    }

    /// Deletes the files unused for longest, sparing `kept`, until the cache is an eighth under
    /// its limit. Returns how much is left.
    #[cfg(not(web))]
    fn prune(&self, kept: &std::collections::HashSet<ImageHash>) -> u64 {
        let mut files = self.files();
        files.sort();
        let mut total: u64 = files.iter().map(|f| f.cost).sum();
        let target = self.max_bytes - self.max_bytes / 8;
        let (before, mut deleted) = (total, 0);
        for file in &files {
            if total <= target {
                break;
            }
            // Anything else in here (a leftover temporary file) isn't worth keeping either.
            let hash = file.path.file_name().and_then(|n| n.to_str()).and_then(image::from_hex);
            if hash.is_some_and(|h| kept.contains(&h)) {
                continue;
            }
            match fs::remove_file(&file.path) {
                Ok(()) => {
                    total -= file.cost;
                    deleted += 1;
                }
                Err(e) => tracing::warn!("deleting {} from the image cache: {e}", file.path.display()),
            }
        }
        tracing::debug!("image cache was {before} bytes: deleted {deleted} files, {total} bytes left");
        total
    }
}

/// A file in the image cache. Sorts by when it was last used, oldest first.
#[cfg(not(web))]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CachedFile {
    used: std::time::SystemTime,
    /// What it counts for towards the limit: its size, or [`MIN_FILE_COST`].
    cost: u64,
    path: PathBuf,
}

/// Reads an identity file (see [`Identity::to_file_string`]).
pub fn load_identity(path: &Path) -> anyhow::Result<Identity> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Identity::parse(&text, "").with_context(|| format!("parsing {}", path.display()))
}

/// Writes an identity file. It holds the secret key.
pub fn save_identity(identity: &Identity, path: &Path) -> anyhow::Result<()> {
    write_atomic(path, &identity.to_file_string())
}

/// The name a new identity gets when the system has none to lend it, as in a browser.
pub const DEFAULT_NICKNAME: &str = "Wanderer";

/// Loads the identity, creating one on first run.
pub fn load_or_create_identity(path: &Path) -> anyhow::Result<Identity> {
    if fs::exists(path) {
        return load_identity(path).context("loading the identity");
    }
    let nickname = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .and_then(|n| fireside_proto::clean_nickname(&n))
        .unwrap_or_else(|| DEFAULT_NICKNAME.to_owned());
    let identity = Identity::generate(nickname)?;
    save_identity(&identity, path)?;
    tracing::info!(uid = %identity.uid(), "created a new identity at {}", path.display());
    Ok(identity)
}

/// The sealed copy of the identity with this UID, if there's one here.
pub fn load_backup(paths: &Paths, uid: Uid) -> anyhow::Result<Option<Backup>> {
    let path = paths.backup(uid);
    if !fs::exists(&path) {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let backup = Backup::from_text(&text).with_context(|| format!("reading {}", path.display()))?;
    anyhow::ensure!(backup.uid() == uid, "{} is of another identity", path.display());
    Ok(Some(backup))
}

pub fn save_backup(paths: &Paths, backup: &Backup) -> anyhow::Result<()> {
    write_atomic(&paths.backup(backup.uid()), &backup.to_text())
}

/// An identity kept on this device but not in use, with its own profile (picture and search
/// position).
#[derive(Debug, Clone)]
pub struct SavedIdentity {
    pub identity: Identity,
    pub profile: Profile,
}

/// Every saved identity, sorted by nickname. Skips unreadable ones (with a warning) and any copy
/// of the active identity left by an interrupted switch.
pub fn list_saved_identities(paths: &Paths, active: Uid) -> Vec<SavedIdentity> {
    let mut out: Vec<SavedIdentity> = fs::entries(&paths.saved())
        .into_iter()
        .filter(|dir| fs::is_dir(dir))
        .filter_map(|dir| match read_saved(&dir) {
            Ok(saved) => Some(saved),
            Err(err) => {
                tracing::warn!("skipping saved identity in {}: {err:#}", dir.display());
                None
            }
        })
        .filter(|s| s.identity.uid() != active)
        .collect();
    out.sort_by_cached_key(|s| (s.identity.nickname.to_lowercase(), s.identity.uid()));
    out
}

fn read_saved(dir: &Path) -> anyhow::Result<SavedIdentity> {
    let identity = load_identity(&dir.join("identity.toml"))?;
    let profile = Profile::load(&dir.join("profile.toml")).unwrap_or_default();
    Ok(SavedIdentity { identity, profile })
}

pub fn load_saved_identity(paths: &Paths, uid: Uid) -> anyhow::Result<SavedIdentity> {
    let saved = read_saved(&paths.saved_dir(uid)).context("that identity isn't saved on this device")?;
    anyhow::ensure!(saved.identity.uid() == uid, "the saved identity for {uid} holds a different key");
    Ok(saved)
}

/// Adds or overwrites a saved identity.
pub fn save_saved_identity(paths: &Paths, identity: &Identity, profile: &Profile) -> anyhow::Result<()> {
    let dir = paths.saved_dir(identity.uid());
    save_identity(identity, &dir.join("identity.toml"))
        .with_context(|| format!("saving the identity in {}", dir.display()))?;
    profile.save(&dir.join("profile.toml"))
}

pub fn delete_saved_identity(paths: &Paths, uid: Uid) -> anyhow::Result<()> {
    let dir = paths.saved_dir(uid);
    fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))
}

/// Deletes a saved identity, its direct messages, its notification settings and the sealed copy of
/// it here (not those on servers).
pub fn forget_identity(paths: &Paths, uid: Uid) -> anyhow::Result<()> {
    delete_saved_identity(paths, uid)?;
    let backup = paths.backup(uid);
    if fs::exists(&backup)
        && let Err(e) = fs::remove_file(&backup)
    {
        tracing::warn!("deleting {}: {e}", backup.display());
    }
    // With any damaged ones set aside.
    let notifications = paths.notifications(uid);
    for file in fs::entries(&paths.notifications_dir()) {
        if file.file_stem() == notifications.file_stem()
            && let Err(e) = fs::remove_file(&file)
        {
            tracing::warn!("deleting {}: {e}", file.display());
        }
    }
    let dms = paths.dms(uid);
    match fs::remove_dir_all(&dms) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("deleting {}", dms.display()))
        }
        _ => Ok(()),
    }
}

/// The identity with this UID, active or saved, read fresh from disk (for exporting).
pub fn find_identity(paths: &Paths, uid: Uid) -> anyhow::Result<Identity> {
    let active = load_identity(&paths.identity()).context("reading the active identity")?;
    if active.uid() == uid {
        return Ok(active);
    }
    Ok(load_saved_identity(paths, uid)?.identity)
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
    if !fs::exists(path) {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)?;
    let file: BookmarkFile = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(file.servers)
}

pub fn save_bookmarks(path: &Path, servers: &[Bookmark]) -> anyhow::Result<()> {
    write_atomic(path, &toml::to_string_pretty(&BookmarkFile { servers: servers.to_vec() })?)
}

#[cfg(test)]
mod tests {
    use fireside_proto::{ProfileLink, UserProfile};

    use super::*;

    #[test]
    fn dms_belong_to_an_identity() {
        let paths = Paths { dir: std::env::temp_dir().join(format!("fireside-test-dms-{}", std::process::id())) };
        let me = Identity::generate("me").unwrap();
        let other = Identity::generate("other").unwrap();
        std::fs::create_dir_all(paths.dir.join("dms")).unwrap();
        std::fs::write(paths.dir.join("dms").join("peer.toml"), "old").unwrap();
        // DMs from before identities had their own folder are the active identity's.
        migrate_dms(&paths, me.uid());
        assert_eq!(std::fs::read_to_string(paths.dms(me.uid()).join("peer.toml")).unwrap(), "old");
        assert!(!paths.dir.join("dms").join("peer.toml").exists());
        // Forgetting an identity takes its DMs with it, and only its.
        save_saved_identity(&paths, &other, &Profile::default()).unwrap();
        std::fs::create_dir_all(paths.dms(other.uid())).unwrap();
        forget_identity(&paths, other.uid()).unwrap();
        assert!(!paths.dms(other.uid()).exists());
        assert!(paths.dms(me.uid()).join("peer.toml").exists());
        std::fs::remove_dir_all(&paths.dir).unwrap();
    }

    #[test]
    fn microphone_cleanup_is_on_for_settings_from_before_it_existed() {
        let old: Settings = toml::from_str("input_volume = 0.5\n").unwrap();
        assert!(old.noise_suppression && old.echo_cancellation);
        let changed = Settings { echo_cancellation: false, ..old };
        assert_eq!(toml::from_str::<Settings>(&toml::to_string_pretty(&changed).unwrap()).unwrap(), changed);
    }

    #[test]
    fn noise_suppression_is_standard_until_strong_is_chosen() {
        // From before there was a choice.
        for (old, level) in [
            ("input_volume = 0.5\n", NoiseSuppression::Standard),
            ("noise_suppression = true\n", NoiseSuppression::Standard),
            ("noise_suppression = false\n", NoiseSuppression::Off),
        ] {
            assert_eq!(toml::from_str::<Settings>(old).unwrap().noise_suppression_level(), level, "{old}");
        }
        for (on, level) in [(true, NoiseSuppression::Strong), (false, NoiseSuppression::Off)] {
            let settings = Settings { noise_suppression: on, strong_noise_suppression: true, ..Settings::default() };
            let loaded: Settings = toml::from_str(&toml::to_string_pretty(&settings).unwrap()).unwrap();
            assert_eq!(loaded, settings, "off remembers the choice");
            assert_eq!(loaded.noise_suppression_level(), level);
            // What the engine starts with.
            assert_eq!(crate::AudioConfig::from_settings(&loaded).noise_suppression, level);
        }
    }

    #[test]
    fn saved_emoji_round_trip_through_toml() {
        let settings = Settings {
            recent_emoji: vec![
                SavedEmoji { emoji: "🔥".into(), server: None, id: 0 },
                SavedEmoji { emoji: "campfire".into(), server: Some(3), id: 7 },
            ],
            favourite_emoji: vec![SavedEmoji { emoji: "parrot".into(), server: Some(2), id: 0 }],
            ..Settings::default()
        };
        let text = toml::to_string_pretty(&settings).unwrap();
        assert_eq!(toml::from_str::<Settings>(&text).unwrap(), settings);
        // Settings saved before there were any still load.
        assert!(toml::from_str::<Settings>("mention_sound = false").unwrap().recent_emoji.is_empty());
    }

    #[test]
    fn profile_round_trips_through_toml() {
        let profile = Profile {
            avatar: Some("ab".repeat(32)),
            search_from: 42,
            card: UserProfile {
                bio: "line one\nline \"two\"".into(),
                banner: Some([224, 122, 59]),
                links: vec![
                    ProfileLink { label: "Site".into(), url: "https://example.com".into() },
                    ProfileLink { label: String::new(), url: "https://example.org/x?y=1".into() },
                ],
            },
        };
        let text = toml::to_string_pretty(&profile).unwrap();
        assert_eq!(toml::from_str::<Profile>(&text).unwrap(), profile);
        // Files from before profile cards still load.
        let old: Profile = toml::from_str("search_from = 7\n").unwrap();
        assert_eq!(old.search_from, 7);
        assert!(old.card.is_empty());
    }

    /// A 1 by 1 GIF with `n` in its colour table, so each is a different image.
    fn tiny_gif(n: u8) -> Vec<u8> {
        let mut gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00".to_vec();
        gif.extend([n, n, n, 255, 255, 255]);
        gif.extend(b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b");
        gif
    }

    /// An empty folder for an image cache, removed when the test ends.
    struct CacheDir(PathBuf);

    impl CacheDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fireside-test-cache-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }

        fn files(&self) -> usize {
            std::fs::read_dir(&self.0).map_or(0, |entries| entries.count())
        }
    }

    impl Drop for CacheDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Makes a file look last used `secs` seconds ago.
    fn last_used_path(path: &Path, secs: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
    }

    fn last_used(store: &ImageStore, hash: &ImageHash, secs: u64) {
        last_used_path(&store.path(hash), secs);
    }

    #[test]
    fn image_cache_drops_what_went_unused_longest() {
        let dir = CacheDir::new("oldest");
        // Room for eight of these: each counts for the least a file can.
        let store = ImageStore::with_limit(dir.0.clone(), 8 * MIN_FILE_COST);
        let hashes: Vec<ImageHash> = (0..8).map(|n| store.put(&tiny_gif(n)).unwrap()).collect();
        // The first is the oldest, the last the newest.
        for (n, hash) in hashes.iter().enumerate() {
            last_used(&store, hash, 1000 - n as u64 * 10);
        }
        assert_eq!(dir.files(), 8);
        // Reading one counts as using it, and one that's kept is spared however old.
        assert_eq!(store.get(&hashes[0]), Some(tiny_gif(0)));
        store.keep(hashes[1]);
        // A ninth is one too many. The oldest go until there's an eighth to spare.
        let ninth = store.put(&tiny_gif(8)).unwrap();
        let left: Vec<usize> = (0..8).filter(|n| store.contains(&hashes[*n])).collect();
        assert_eq!(left, [0, 1, 4, 5, 6, 7]);
        assert!(store.contains(&ninth));
        // So the next one fits without deleting anything, and the one after doesn't.
        store.put(&tiny_gif(9)).unwrap();
        assert_eq!(dir.files(), 8);
        store.put(&tiny_gif(10)).unwrap();
        assert_eq!(dir.files(), 7);
        assert!(store.contains(&hashes[1]) && !store.contains(&hashes[4]) && !store.contains(&hashes[5]));
        // Storing one that's already there changes nothing.
        store.put(&tiny_gif(10)).unwrap();
        store.put(&tiny_gif(10)).unwrap();
        assert_eq!(dir.files(), 7);
    }

    #[test]
    fn image_cache_counts_what_was_already_there() {
        let dir = CacheDir::new("leftover");
        // An earlier run, or a version with no limit, left more than fits.
        let before = ImageStore::with_limit(dir.0.clone(), 100 * MIN_FILE_COST);
        let old: Vec<ImageHash> = (0..20).map(|n| before.put(&tiny_gif(n)).unwrap()).collect();
        for (n, hash) in old.iter().enumerate() {
            last_used(&before, hash, 1000 - n as u64 * 10);
        }
        // So does something that isn't an image, like a write that never finished.
        std::fs::write(dir.0.join("abandoned.tmp"), b"half an image").unwrap();
        last_used_path(&dir.0.join("abandoned.tmp"), 5000);
        assert_eq!(dir.files(), 21);
        // The first image this run brings it back under: the new one and the six newest.
        let store = ImageStore::with_limit(dir.0.clone(), 8 * MIN_FILE_COST);
        let new = store.put(&tiny_gif(200)).unwrap();
        assert_eq!(dir.files(), 7);
        assert!(store.contains(&new));
        assert!(old[14..].iter().all(|hash| store.contains(hash)));
        assert!(!dir.0.join("abandoned.tmp").exists());
    }

    #[test]
    fn image_cache_keeps_pictures_you_picked() {
        let dir = CacheDir::new("picked");
        let store = ImageStore::with_limit(dir.0.clone(), 4 * MIN_FILE_COST);
        let mine = store.put_local(&tiny_gif(0)).unwrap();
        last_used(&store, &mine, 100_000);
        for n in 1..40 {
            store.put(&tiny_gif(n)).unwrap();
        }
        assert!(dir.files() <= 4, "{} files", dir.files());
        assert_eq!(store.get(&mine), Some(tiny_gif(0)));
        // What's kept still counts: with nothing else left to delete, the cache stays over.
        let kept: Vec<ImageHash> = (100..110).map(|n| store.put_local(&tiny_gif(n)).unwrap()).collect();
        assert!(kept.iter().all(|hash| store.contains(hash)) && store.contains(&mine));
    }

    #[test]
    fn image_cache_counts_each_image_once_when_several_arrive_together() {
        let dir = CacheDir::new("together");
        // Exactly room for these, so counting any of them twice would delete one.
        let store = ImageStore::with_limit(dir.0.clone(), 16 * MIN_FILE_COST);
        let start = std::sync::Barrier::new(16);
        std::thread::scope(|scope| {
            for n in 0..16 {
                let (store, start) = (&store, &start);
                scope.spawn(move || {
                    start.wait();
                    store.put(&tiny_gif(n)).unwrap();
                });
            }
        });
        assert_eq!(dir.files(), 16);
    }

    #[test]
    fn image_cache_only_hands_back_images_within_the_limits() {
        let dir = CacheDir::new("limits");
        let store = ImageStore::new(dir.0.clone());
        // Cached when the limits were looser: a GIF that says it's 8192 pixels wide.
        let mut huge = tiny_gif(1);
        huge[6..8].copy_from_slice(&8192u16.to_le_bytes());
        let hash = image::hash(&huge);
        assert!(store.put(&huge).is_err() && store.put_local(&huge).is_err());
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(store.path(&hash), &huge).unwrap();
        assert!(store.contains(&hash));
        assert_eq!(store.get(&hash), None);
        // A file that's been damaged isn't handed back either.
        let good = tiny_gif(2);
        let hash = store.put(&good).unwrap();
        assert_eq!(store.get(&hash), Some(good));
        std::fs::write(store.path(&hash), b"GIF89a").unwrap();
        assert_eq!(store.get(&hash), None);
    }
}
