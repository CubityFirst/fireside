//! On-disk client state: the identity, profile, settings, server list and image cache.
//!
//! Lives in the platform config directory (e.g. `%APPDATA%\Fireside` on Windows). Set
//! `FIRESIDE_HOME` to use another directory, e.g. to run two clients with different identities
//! on one machine. In the browser it's the site's `localStorage` (see [`crate::fs`]), except the
//! image cache, which is in IndexedDB (see `crate::saved`).

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::Context;
use fireside_audio::{AudioDevice, NoiseSuppression};
use fireside_identity::backup::Backup;
use fireside_identity::{Identity, Uid};
use fireside_proto::{ImageHash, image};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::fs;
use crate::notifications::{LoadError, set_aside, set_aside_as};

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

    /// Closes what's secret to other accounts on this computer, for files from before the app made
    /// them so. The folder itself stays as it is: you may have shared it on purpose.
    #[cfg(unix)]
    pub fn make_private(&self) {
        fs::tighten(&self.identity());
        for folder in ["identities", "dms", "backups"] {
            fs::tighten(&self.dir.join(folder));
        }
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

/// [`write_atomic`] for what can't be had again (see [`fs::write_durable`]).
fn write_durable(path: &Path, text: &str) -> anyhow::Result<()> {
    fs::write_durable(path, text.as_bytes()).with_context(|| format!("writing {}", path.display()))
}

/// `None` if there's no such file.
fn read_text(path: &Path) -> Result<Option<String>, LoadError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == ErrorKind::InvalidData => Err(LoadError::Damaged(e.to_string())),
        Err(e) => Err(LoadError::Unreadable(e.to_string())),
    }
}

fn read_toml<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, LoadError> {
    let parse = |text: String| toml::from_str(&text).map_err(|e| LoadError::Damaged(e.message().to_owned()));
    read_text(path)?.map(parse).transpose()
}

pub(crate) fn load_toml<T: DeserializeOwned + Default>(path: &Path) -> Result<T, LoadError> {
    Ok(read_toml(path)?.unwrap_or_default())
}

/// What the core remembers about the local user besides the identity itself.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Profile {
    /// The UID this is the profile of, which tells whether `profile.toml` is the active identity's
    /// or was left by a switch that stopped part-way. `None` in files from before this was kept,
    /// and in memory while the active identity's hasn't been read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// SHA-256 (hex) of the profile picture in the image cache.
    pub avatar: Option<String>,
    /// Next counter the identity search tries, so stopping and restarting doesn't redo work.
    pub search_from: u64,
    /// Bio, links and banner colour for the profile card. Last, because TOML tables follow
    /// plain values.
    pub card: fireside_proto::UserProfile,
}

impl Profile {
    pub fn load(path: &Path) -> Result<Self, LoadError> {
        load_toml(path)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_durable(path, &toml::to_string_pretty(self)?)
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
    /// Microphone device name; `None` is the system default. See [`Self::device`].
    pub input_device: Option<String>,
    /// Which of the microphones with that name. `None` in settings from before this was kept.
    pub input_device_id: Option<String>,
    /// Speaker device name; `None` is the default communications device (Windows), else the
    /// system default.
    pub output_device: Option<String>,
    /// Which of the speakers with that name.
    pub output_device_id: Option<String>,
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
    /// The cameras whose picture is flipped, by [`CameraId`](crate::video::CameraId).
    pub mirrored_cameras: std::collections::BTreeSet<String>,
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

    /// The microphone (`input`) or speakers chosen, `None` for the default.
    pub fn device(&self, input: bool) -> Option<AudioDevice> {
        let (name, id) = if input {
            (&self.input_device, &self.input_device_id)
        } else {
            (&self.output_device, &self.output_device_id)
        };
        Some(AudioDevice { name: name.clone()?, id: id.clone() })
    }

    pub fn set_device(&mut self, input: bool, device: Option<AudioDevice>) {
        let (name, id) = device.map_or((None, None), |device| (Some(device.name), device.id));
        if input {
            (self.input_device, self.input_device_id) = (name, id);
        } else {
            (self.output_device, self.output_device_id) = (name, id);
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
            input_device_id: None,
            output_device: None,
            output_device_id: None,
            input_volume: 1.0,
            output_volume: 1.0,
            echo_cancellation: true,
            noise_suppression: true,
            strong_noise_suppression: false,
            hardware_encoding: true,
            hardware_decoding: true,
            local_users: Default::default(),
            stream_volumes: Default::default(),
            mirrored_cameras: Default::default(),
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
    pub fn load(path: &Path) -> Result<Self, LoadError> {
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

/// Most a browser saves for the next visit, of pictures and of clips each: together what the disk's
/// image cache may take.
#[cfg(web)]
const SAVED_BYTES: u64 = 128 * 1024 * 1024;

/// The least a cached file counts for, however small: about what it takes on disk. So the limit
/// also bounds how many files there can be.
pub(crate) const MIN_FILE_COST: u64 = 4096;

/// Content-addressed image cache on disk, at most [`IMAGE_CACHE_BYTES`] of it. Also keeps
/// soundboard clips ([`ImageStore::sounds`]), with no limit.
///
/// Once it's larger than that, the files unused for longest are deleted until it's an eighth
/// under, so the next image doesn't set it off again. Anything a server sent can be fetched
/// again. What can't be is never deleted: pictures you picked yourself, and those of the people
/// you've messaged (see [`ImageStore::keep`]).
///
/// In the browser, what servers send is kept in memory, oldest dropped first, and saved for the next
/// visit in IndexedDB (see [`Saved`](crate::saved::Saved)), as it would soon fill the site's few
/// megabytes of `localStorage`. IndexedDB only answers later, so [`ImageStore::get`] doesn't look
/// there: [`ImageStore::saved`] does, when something is about to be fetched. Pictures you picked
/// yourself ([`ImageStore::put_local`]) are in `localStorage`, since a server may ask for them.
#[derive(Debug, Clone)]
pub struct ImageStore {
    dir: PathBuf,
    /// Says whether bytes are acceptable, and their hash.
    check: fn(&[u8]) -> Result<ImageHash, &'static str>,
    max_bytes: u64,
    state: std::sync::Arc<std::sync::Mutex<ImageStoreState>>,
    #[cfg(web)]
    saved: std::rc::Rc<crate::saved::Saved>,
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
        Self {
            #[cfg(web)]
            saved: crate::saved::Saved::open(&dir, SAVED_BYTES),
            dir,
            check: image::validate,
            max_bytes,
            state: Default::default(),
        }
    }

    /// A cache of soundboard clips (see [`fireside_proto::sound`]) rather than images. It has no
    /// limit: a clip that was deleted wouldn't be fetched again when someone played it, only
    /// when its server next listed it.
    pub fn sounds(dir: PathBuf) -> Self {
        Self { check: fireside_proto::sound::validate, ..Self::with_limit(dir, u64::MAX) }
    }

    /// A cache on a slow disk: each image takes 10 ms or so.
    #[cfg(test)]
    pub fn slow(dir: PathBuf) -> Self {
        let check = |bytes: &[u8]| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            image::validate(bytes)
        };
        Self { check, ..Self::new(dir) }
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

    /// The bytes for `hash`, if this browser saved them on an earlier visit, under the same
    /// conditions as [`ImageStore::get`]'s.
    #[cfg(web)]
    pub(crate) async fn saved(&self, hash: &ImageHash) -> Option<Vec<u8>> {
        let bytes = self.saved.read(hash).await?;
        if (self.check)(&bytes) != Ok(*hash) {
            self.saved.forget(hash);
            return None;
        }
        Some(bytes)
    }

    /// Never deletes `hash` to make room, from now until the app closes: an image no server
    /// could be asked for again.
    pub fn keep(&self, hash: ImageHash) {
        #[cfg(not(web))]
        self.state.lock().unwrap().kept.insert(hash);
        // In the browser pictures you picked are never deleted, and others are only shown once a
        // server mentions them, which can send them again.
        #[cfg(web)]
        let _ = hash;
    }

    /// Validates and caches an image from a server. Returns its hash.
    pub fn put(&self, bytes: &[u8]) -> anyhow::Result<ImageHash> {
        let hash = (self.check)(bytes).map_err(anyhow::Error::msg)?;
        #[cfg(web)]
        {
            self.saved.save(hash, bytes);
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
            if fs::read(&path).ok().as_deref() != Some(bytes) {
                fs::write_atomic(&path, bytes)?;
            }
        }
        #[cfg(not(web))]
        self.write(&hash, bytes)?;
        Ok(hash)
    }

    /// Writes an image that isn't cached yet, or whose file is damaged, then makes room if the
    /// cache has outgrown its limit. One at a time, so each is counted once and none is deleted
    /// half written.
    #[cfg(not(web))]
    fn write(&self, hash: &ImageHash, bytes: &[u8]) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        let path = self.path(hash);
        match fs::read(&path) {
            // What it replaces was counted, so everything is counted again.
            Ok(cached) if cached != bytes => state.bytes = None,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            _ => return Ok(()),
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

/// Which files to delete so that a cache holding `files` (when each was last used, what it counts for,
/// and its hash) is an eighth under `max_bytes`: as [`ImageStore::prune`], for the browser's.
#[cfg(any(web, test))]
pub(crate) fn unused_longest(mut files: Vec<(u64, u64, ImageHash)>, max_bytes: u64) -> Vec<ImageHash> {
    files.sort();
    let mut total: u64 = files.iter().map(|(_, cost, _)| cost).sum();
    let target = max_bytes - max_bytes / 8;
    let mut dropped = Vec::new();
    for (_, cost, hash) in files {
        if total <= target {
            break;
        }
        total -= cost;
        dropped.push(hash);
    }
    dropped
}

/// Reads an identity file (see [`Identity::to_file_string`]).
pub fn load_identity(path: &Path) -> anyhow::Result<Identity> {
    let read = || format!("reading {}", path.display());
    read_identity(path).with_context(read)?.context("there's no such file").with_context(read)
}

/// `None` if there's no such file.
fn read_identity(path: &Path) -> Result<Option<Identity>, LoadError> {
    let parse = |text: String| Identity::parse(&text, "").map_err(|e| LoadError::Damaged(e.to_string()));
    read_text(path)?.map(parse).transpose()
}

/// Writes an identity file. It holds the secret key.
pub fn save_identity(identity: &Identity, path: &Path) -> anyhow::Result<()> {
    write_durable(path, &identity.to_file_string())
}

/// The name a new identity gets when the system has none to lend it, as in a browser.
pub const DEFAULT_NICKNAME: &str = "Wanderer";

/// Loads the identity, creating one on first run. One that's there but can't be loaded is an error,
/// and stays as it is.
pub fn load_or_create_identity(path: &Path) -> anyhow::Result<Identity> {
    if let Some(identity) = read_identity(path).with_context(|| format!("loading {}", path.display()))? {
        return Ok(identity);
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

/// The identity saved with this UID, if there is one. A damaged one is set aside, and counts as
/// none. One that can't be read is an error, so that nothing is saved over it.
pub fn load_saved_identity(paths: &Paths, uid: Uid) -> anyhow::Result<Option<SavedIdentity>> {
    let path = paths.saved_dir(uid).join("identity.toml");
    let identity = match read_identity(&path) {
        Err(LoadError::Damaged(why)) => {
            tracing::error!("setting {} aside: {why}", path.display());
            set_aside(&path).with_context(|| format!("setting {} aside", path.display()))?;
            None
        }
        read => read.with_context(|| format!("reading {}", path.display()))?,
    };
    let Some(identity) = identity else { return Ok(None) };
    anyhow::ensure!(identity.uid() == uid, "the saved identity for {uid} holds a different key");
    let profile = load_saved_profile(paths, uid)?.unwrap_or_default();
    Ok(Some(SavedIdentity { identity, profile }))
}

/// The profile saved with this UID, if there is one, on the same terms as [`load_saved_identity`].
pub(crate) fn load_saved_profile(paths: &Paths, uid: Uid) -> anyhow::Result<Option<Profile>> {
    read_profile(paths, &paths.saved_dir(uid).join("profile.toml"))
}

/// Reads a profile, or sets it aside if it's damaged: beside `profile.toml`, since a saved
/// identity's folder goes once it's in use.
fn read_profile(paths: &Paths, path: &Path) -> anyhow::Result<Option<Profile>> {
    match read_toml::<Profile>(path) {
        Err(LoadError::Damaged(why)) => {
            tracing::error!("setting {} aside: {why}", path.display());
            set_aside_as(path, &paths.profile()).with_context(|| format!("setting {} aside", path.display()))?;
            Ok(None)
        }
        read => read.with_context(|| format!("reading {}", path.display())),
    }
}

/// The profile of the active identity. Finishes a switch to it that stopped part-way, which leaves
/// `profile.toml` as the old identity's and the new one's in its saved copy. Also returns whether
/// `profile.toml` was damaged, and set aside.
pub(crate) fn load_active_profile(paths: &Paths, uid: Uid) -> anyhow::Result<(Profile, bool)> {
    let owner = Some(uid.to_string());
    let there = fs::exists(&paths.profile());
    let read = read_profile(paths, &paths.profile())?;
    let damaged = there && read.is_none();
    let mut profile = read.unwrap_or_default();
    let mut finished = profile.owner == owner;
    let other = profile.owner.as_deref().and_then(Uid::parse).filter(|other| *other != uid);
    // From before profiles said whose they are, one with a whole saved copy was left by a switch.
    if !finished && (other.is_some() || fs::is_file(&paths.saved_dir(uid).join("identity.toml"))) {
        let saved = load_saved_profile(paths, uid)?;
        if let Some(other) = other {
            // A switch saved this already, but something else may have replaced identity.toml.
            let copy = paths.saved_dir(other).join("profile.toml");
            if !fs::exists(&copy) {
                profile.save(&copy)?;
            }
            profile = Profile::default();
        }
        if let Some(saved) = saved {
            profile = saved;
        }
        profile.owner = owner.clone();
        // The saved copy stays until this works, for the next start.
        match profile.save(&paths.profile()) {
            Ok(()) => finished = true,
            Err(e) => tracing::error!("finishing an identity switch: {e:#}"),
        }
    }
    if finished && let Err(e) = delete_saved_identity(paths, uid) {
        tracing::warn!("removing the saved copy of the active identity: {e:#}");
    }
    profile.owner = owner;
    Ok((profile, damaged))
}

/// Adds or overwrites a saved identity. The profile goes first: without its key it's nobody's, but
/// an identity without its profile would look like one that never had any.
pub fn save_saved_identity(paths: &Paths, identity: &Identity, profile: &Profile) -> anyhow::Result<()> {
    let dir = paths.saved_dir(identity.uid());
    profile.save(&dir.join("profile.toml"))?;
    save_identity(identity, &dir.join("identity.toml"))
}

/// Makes a deletion of something that's gone already a success.
fn gone(deleted: io::Result<()>) -> io::Result<()> {
    match deleted {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        deleted => deleted,
    }
}

pub fn delete_saved_identity(paths: &Paths, uid: Uid) -> anyhow::Result<()> {
    let dir = paths.saved_dir(uid);
    gone(fs::remove_dir_all(&dir)).with_context(|| format!("deleting {}", dir.display()))
}

/// Deletes a saved identity, its direct messages, its notification settings and the sealed copy of
/// it here (not those on servers). Its key goes last: until everything else is gone it's still
/// listed, to try again.
pub fn forget_identity(paths: &Paths, uid: Uid) -> anyhow::Result<()> {
    let dms = paths.dms(uid);
    gone(fs::remove_dir_all(&dms)).with_context(|| format!("deleting {}", dms.display()))?;
    let notifications = paths.notifications(uid);
    let mut files = fs::entries(&paths.notifications_dir());
    // With any damaged ones set aside.
    files.retain(|file| file.file_stem() == notifications.file_stem());
    files.extend([paths.backup(uid), paths.saved_dir(uid).join("profile.toml")]);
    for file in files {
        gone(fs::remove_file(&file)).with_context(|| format!("deleting {}", file.display()))?;
    }
    delete_saved_identity(paths, uid)
}

/// The identity with this UID, active or saved, read fresh from disk (for exporting).
pub fn find_identity(paths: &Paths, uid: Uid) -> anyhow::Result<Identity> {
    let active = load_identity(&paths.identity()).context("reading the active identity")?;
    if active.uid() == uid {
        return Ok(active);
    }
    let saved = load_identity(&paths.saved_dir(uid).join("identity.toml"))
        .context("that identity isn't saved on this device")?;
    anyhow::ensure!(saved.uid() == uid, "the saved identity for {uid} holds a different key");
    Ok(saved)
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

pub fn load_bookmarks(path: &Path) -> Result<Vec<Bookmark>, LoadError> {
    Ok(load_toml::<BookmarkFile>(path)?.servers)
}

pub fn save_bookmarks(path: &Path, servers: &[Bookmark]) -> anyhow::Result<()> {
    write_durable(path, &toml::to_string_pretty(&BookmarkFile { servers: servers.to_vec() })?)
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
    fn forgetting_an_identity_can_be_tried_again() {
        let home = CacheDir::new("forget");
        let paths = Paths { dir: home.0.clone() };
        let identity = Identity::generate("other").unwrap();
        let uid = identity.uid();
        save_saved_identity(&paths, &identity, &Profile::default()).unwrap();
        // Its messages can't be deleted, for want of a folder.
        std::fs::create_dir_all(paths.dir.join("dms")).unwrap();
        std::fs::write(paths.dms(uid), "in the way").unwrap();
        assert!(forget_identity(&paths, uid).is_err());
        assert!(load_saved_identity(&paths, uid).unwrap().is_some());
        std::fs::remove_file(paths.dms(uid)).unwrap();
        forget_identity(&paths, uid).unwrap();
        assert!(load_saved_identity(&paths, uid).unwrap().is_none());
        forget_identity(&paths, uid).expect("nothing left to delete");
    }

    #[test]
    fn a_switch_that_stopped_part_way_is_finished_without_losing_a_profile() {
        let home = CacheDir::new("switch");
        let paths = Paths { dir: home.0.clone() };
        let (old, new) = (Identity::generate("old").unwrap(), Identity::generate("new").unwrap());
        let copy = paths.saved_dir(new.uid());
        let bio =
            |text: &str| Profile { card: UserProfile { bio: text.into(), ..Default::default() }, ..Default::default() };
        let owned = |by: &Identity, text: &str| Profile { owner: Some(by.uid().to_string()), ..bio(text) };
        let expect = |text: &str| {
            assert_eq!(load_active_profile(&paths, new.uid()).unwrap(), (owned(&new, text), false));
            assert_eq!(Profile::load(&paths.profile()).unwrap(), owned(&new, text));
            assert!(!copy.exists());
        };

        // It stopped before profile.toml was the new identity's.
        owned(&old, "old").save(&paths.profile()).unwrap();
        save_saved_identity(&paths, &new, &bio("new")).unwrap();
        expect("new");
        // It got that far, but the copy couldn't be deleted, and the profile was changed since.
        save_saved_identity(&paths, &new, &bio("before")).unwrap();
        expect("new");
        // From before profiles said whose they are: the copy counts, if it has one.
        bio("old").save(&paths.profile()).unwrap();
        save_saved_identity(&paths, &new, &bio("new")).unwrap();
        expect("new");
        bio("mine").save(&paths.profile()).unwrap();
        save_identity(&new, &copy.join("identity.toml")).unwrap();
        expect("mine");
        // Something else replaced identity.toml: the other identity's profile is kept for it.
        let other = paths.saved_dir(old.uid());
        std::fs::remove_dir_all(&other).unwrap();
        owned(&old, "old").save(&paths.profile()).unwrap();
        expect("");
        assert_eq!(Profile::load(&other.join("profile.toml")).unwrap(), owned(&old, "old"));

        // One that can't be read isn't taken for an empty one.
        owned(&old, "old").save(&paths.profile()).unwrap();
        std::fs::create_dir_all(copy.join("profile.toml")).unwrap();
        assert!(load_active_profile(&paths, new.uid()).is_err());
        assert_eq!(Profile::load(&paths.profile()).unwrap(), owned(&old, "old"));
        // A damaged one is kept, but not in the folder that goes.
        std::fs::remove_dir(copy.join("profile.toml")).unwrap();
        std::fs::write(copy.join("profile.toml"), "bio = ").unwrap();
        expect("");
        assert_eq!(std::fs::read_to_string(paths.dir.join("profile.damaged-1")).unwrap(), "bio = ");
        // Nor is a damaged profile.toml lost, and the caller hears of it.
        std::fs::write(paths.profile(), "avatar = 1").unwrap();
        assert_eq!(load_active_profile(&paths, new.uid()).unwrap(), (owned(&new, ""), true));
        assert_eq!(std::fs::read_to_string(paths.dir.join("profile.damaged-2")).unwrap(), "avatar = 1");
    }

    #[test]
    fn a_damaged_saved_identity_makes_way_for_a_good_copy() {
        let home = CacheDir::new("damaged-identity");
        let paths = Paths { dir: home.0.clone() };
        let identity = Identity::generate("other").unwrap();
        let dir = paths.saved_dir(identity.uid());
        save_saved_identity(&paths, &identity, &Profile { search_from: 7, ..Default::default() }).unwrap();
        std::fs::write(dir.join("identity.toml"), "half").unwrap();
        assert!(load_saved_identity(&paths, identity.uid()).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(dir.join("identity.damaged-1")).unwrap(), "half");
        assert_eq!(load_saved_profile(&paths, identity.uid()).unwrap().unwrap().search_from, 7);
    }

    #[test]
    fn microphone_cleanup_is_on_for_settings_from_before_it_existed() {
        let old: Settings = toml::from_str("input_volume = 0.5\n").unwrap();
        assert!(old.noise_suppression && old.echo_cancellation);
        let changed = Settings { echo_cancellation: false, ..old };
        assert_eq!(toml::from_str::<Settings>(&toml::to_string_pretty(&changed).unwrap()).unwrap(), changed);
    }

    #[test]
    fn devices_are_kept_by_name_and_id() {
        // From before ids were kept.
        let mut settings: Settings = toml::from_str("input_device = \"Headset\"\n").unwrap();
        assert_eq!((settings.device(true), settings.device(false)), (Some("Headset".into()), None));
        let speakers = AudioDevice { name: "HDMI".into(), id: Some("hw:CARD=1,DEV=3".into()) };
        settings.set_device(false, Some(speakers.clone()));
        let text = toml::to_string_pretty(&settings).unwrap();
        // An older app reads the name as it always has.
        assert!(text.contains("output_device = \"HDMI\"\n"), "{text}");
        let mut loaded: Settings = toml::from_str(&text).unwrap();
        assert_eq!((loaded.device(true), loaded.device(false)), (Some("Headset".into()), Some(speakers)));
        loaded.set_device(false, None);
        assert_eq!((loaded.output_device, loaded.output_device_id), (None, None));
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
            owner: Some("me".into()),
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

    /// Whoever else has an account on this computer can't read who you are or your messages, nor
    /// what an older version left open to them.
    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        let dir = std::env::temp_dir().join(format!("fireside-test-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { dir: dir.clone() };
        paths.make_private();
        assert!(!dir.exists(), "nothing to do yet, and nothing made");

        fs::create_dir_all(&dir.join("dms")).unwrap();
        write_durable(&paths.identity(), "me").unwrap();
        fs::write(&dir.join("new"), b"x").unwrap();
        fs::append(&dir.join("log"), b"x").unwrap();
        assert_eq!([mode(&dir), mode(&dir.join("dms"))], [0o700; 2]);
        assert_eq!([mode(&paths.identity()), mode(&dir.join("new")), mode(&dir.join("log"))], [0o600; 3]);

        set(&dir, 0o755);
        set(&dir.join("dms"), 0o775);
        set(&paths.identity(), 0o664);
        paths.make_private();
        assert_eq!([mode(&dir.join("dms")), mode(&paths.identity())], [0o700, 0o600]);
        assert_eq!(mode(&dir), 0o755, "yours to share");
        // Let one group in on purpose.
        set(&paths.identity(), 0o640);
        paths.make_private();
        assert_eq!(mode(&paths.identity()), 0o640);
        std::fs::remove_dir_all(&dir).unwrap();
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
        let left: Vec<usize> = (0..8).filter(|n| store.path(&hashes[*n]).exists()).collect();
        assert_eq!(left, [0, 1, 4, 5, 6, 7]);
        assert!(store.path(&ninth).exists());
        // So the next one fits without deleting anything, and the one after doesn't.
        store.put(&tiny_gif(9)).unwrap();
        assert_eq!(dir.files(), 8);
        store.put(&tiny_gif(10)).unwrap();
        assert_eq!(dir.files(), 7);
        assert!(
            store.path(&hashes[1]).exists() && !store.path(&hashes[4]).exists() && !store.path(&hashes[5]).exists()
        );
        // Storing one that's already there changes nothing.
        store.put(&tiny_gif(10)).unwrap();
        store.put(&tiny_gif(10)).unwrap();
        assert_eq!(dir.files(), 7);
    }

    #[test]
    fn a_browser_drops_the_same_images_as_a_disk() {
        let dir = CacheDir::new("browser");
        let before = ImageStore::with_limit(dir.0.clone(), 100 * MIN_FILE_COST);
        let mut files = Vec::new();
        for n in 0..20 {
            let hash = before.put(&tiny_gif(n)).unwrap();
            // Out of order, so neither the names nor the order they came in decide.
            let age = u64::from(n) * 7 % 20 * 10 + 10;
            last_used(&before, &hash, age);
            files.push((1000 - age, MIN_FILE_COST, hash));
        }
        for limit in [30, 20, 17, 9, 8, 1] {
            let store = ImageStore::with_limit(dir.0.clone(), limit * MIN_FILE_COST);
            store.prune(&Default::default());
            let dropped = unused_longest(files.clone(), store.max_bytes);
            files.retain(|(.., hash)| !dropped.contains(hash));
            assert!(files.iter().all(|(.., hash)| store.path(hash).exists()), "room for {limit}");
            assert_eq!(dir.files(), files.len(), "room for {limit}");
        }
        assert!(files.is_empty());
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
        assert!(store.path(&new).exists());
        assert!(old[14..].iter().all(|hash| store.path(hash).exists()));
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
        assert!(kept.iter().all(|hash| store.path(hash).exists()) && store.path(&mine).exists());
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
        assert!(store.path(&hash).exists());
        assert_eq!(store.get(&hash), None);
        // A file that's been damaged isn't handed back either, and is replaced by an intact one.
        let good = tiny_gif(2);
        let hash = store.put(&good).unwrap();
        for put in [ImageStore::put, ImageStore::put_local] {
            assert_eq!(store.get(&hash), Some(good.clone()));
            std::fs::write(store.path(&hash), b"GIF89a").unwrap();
            assert_eq!(store.get(&hash), None);
            put(&store, &good).unwrap();
        }
        assert_eq!(store.get(&hash), Some(good));
    }
}
