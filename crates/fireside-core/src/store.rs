//! On-disk client state: the identity, profile, settings, server list and image cache.
//!
//! Lives in the platform config directory (e.g. `%APPDATA%\Fireside` on Windows). Set
//! `FIRESIDE_HOME` to use another directory, e.g. to run two clients with different identities
//! on one machine. In the browser it's the site's `localStorage` (see [`crate::fs`]), except the
//! image cache.

use std::path::{Path, PathBuf};

use anyhow::Context;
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
    pub local_users: std::collections::BTreeMap<String, LocalUser>,
    /// Load images linked in chat automatically. Off by default: fetching a link shows its host
    /// your IP address. When off, each image is a placeholder that loads on click.
    pub show_link_images: bool,
    /// Play a chime when someone mentions you (`@you` or `you:`) in chat.
    pub mention_sound: bool,
    /// Flash the taskbar button when someone mentions you while the window is in the background.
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
            local_users: Default::default(),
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
}

/// Content-addressed image cache on disk. Also keeps soundboard clips ([`ImageStore::sounds`]).
///
/// In the browser, images other servers send are only kept in memory: they'd soon fill the site's
/// few megabytes of `localStorage`, and servers send them again after a reload. Pictures you
/// picked yourself ([`ImageStore::put_local`]) are saved, since a server may ask for them.
#[derive(Debug, Clone)]
pub struct ImageStore {
    dir: PathBuf,
    /// Says whether bytes are acceptable, and their hash.
    check: fn(&[u8]) -> Result<ImageHash, &'static str>,
    #[cfg(web)]
    memory: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<ImageHash, Vec<u8>>>>,
}

impl ImageStore {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            check: image::validate,
            #[cfg(web)]
            memory: Default::default(),
        }
    }

    /// A cache of soundboard clips (see [`fireside_proto::sound`]) rather than images.
    pub fn sounds(dir: PathBuf) -> Self {
        Self { check: fireside_proto::sound::validate, ..Self::new(dir) }
    }

    fn path(&self, hash: &ImageHash) -> PathBuf {
        self.dir.join(image::to_hex(hash))
    }

    /// The bytes for `hash`, if cached and intact.
    pub fn get(&self, hash: &ImageHash) -> Option<Vec<u8>> {
        #[cfg(web)]
        if let Some(bytes) = self.memory.lock().unwrap().get(hash) {
            return Some(bytes.clone());
        }
        let bytes = fs::read(&self.path(hash)).ok()?;
        (image::hash(&bytes) == *hash).then_some(bytes)
    }

    pub fn contains(&self, hash: &ImageHash) -> bool {
        #[cfg(web)]
        if self.memory.lock().unwrap().contains_key(hash) {
            return true;
        }
        fs::exists(&self.path(hash))
    }

    /// Validates and caches an image from a server. Returns its hash.
    pub fn put(&self, bytes: &[u8]) -> anyhow::Result<ImageHash> {
        #[cfg(web)]
        {
            let hash = (self.check)(bytes).map_err(anyhow::Error::msg)?;
            self.memory.lock().unwrap().insert(hash, bytes.to_vec());
            Ok(hash)
        }
        #[cfg(not(web))]
        self.put_local(bytes)
    }

    /// Validates and stores a picture the user picked, which is kept in the browser too.
    pub fn put_local(&self, bytes: &[u8]) -> anyhow::Result<ImageHash> {
        let hash = (self.check)(bytes).map_err(anyhow::Error::msg)?;
        let path = self.path(&hash);
        if !fs::exists(&path) {
            fs::write_atomic(&path, bytes)?;
        }
        Ok(hash)
    }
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

/// Deletes a saved identity and its direct messages.
pub fn forget_identity(paths: &Paths, uid: Uid) -> anyhow::Result<()> {
    delete_saved_identity(paths, uid)?;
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
}
