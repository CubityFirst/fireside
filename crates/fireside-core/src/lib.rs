//! Fireside client engine. Owns the identity and every server connection, and runs on its own
//! tokio runtime thread so the UI thread never blocks on the network.
//!
//! It also builds for browsers (`wasm32-unknown-unknown`), where it runs on the page's event
//! loop, connects over WebTransport (see `conn::web`) and keeps its files in `localStorage` (see
//! [`fs`]) and its pictures in IndexedDB (see `saved`). Voice, screen sharing, GIF search, linked
//! images and updates aren't in the browser build yet: screen sharing's commands and events don't
//! exist there, and the rest do nothing.
//!
//! The UI talks to it through [`CoreHandle`] (commands in) and an event sink closure (events
//! out). The core knows nothing about the UI toolkit, so it can be driven by tests, a CLI or a
//! headless bot as easily as by the Rune app.

// For its features alone (see tools/shared-deps.py).
#[cfg(windows)]
use fireside_deps as _;

mod conn;
pub mod dm;
pub mod files;
pub mod fs;
pub mod gifs;
mod idle;
mod images;
pub mod invite;
pub mod link_images;
pub mod message_link;
pub mod notifications;
mod rt;
#[cfg(web)]
mod saved;
pub mod sign_in;
mod sounds;
pub mod store;
#[cfg(not(web))]
mod tls;
#[cfg(not(web))]
pub use fireside_update as update;
#[cfg(not(web))]
mod uplink;
#[cfg(not(web))]
pub mod video;
#[cfg(web)]
#[path = "video_web.rs"]
pub mod video;
mod voice;
pub mod voice_messages;
mod watch;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::Context;

use fireside_identity::SearchProgress;
use fireside_proto::video::StreamId;
use fireside_proto::{
    Category, Channel, ClientMsg, ImageHash, RejectReason, Role, ServerInfo, ServerMsg, SessionId, UserInfo,
    UserProfile,
};
use tokio::sync::mpsc;

/// The files voice messages are ([`voice_message::VoiceMessage`]).
pub use fireside_audio::vad::SILENCE_DB;
pub use fireside_audio::voice_message;
/// Making soundboard clips from audio files ([`sound::from_file`]).
pub use fireside_audio::{AudioDevice, NoiseSuppression, sound};
pub use fireside_identity::{DEFAULT_SECURITY_LEVEL, Identity, Uid, backup};
pub use voice::{AudioConfig, Traffic, VoiceStats};

use crate::images::Images;
use crate::rt::Instant;
use crate::store::{Paths, Profile};

/// The app's identifier for a saved server (its bookmark id).
pub type ServerId = u64;

/// How often to look for a new release when automatic checks are on.
const UPDATE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How often to check whether the user has gone idle (or come back).
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const PROFILE_DAMAGED: &str = "Your profile is damaged, so it's empty. The damaged file is kept beside the new one.";
/// How often a running identity search reports progress.
const IMPROVE_REPORT_INTERVAL: Duration = Duration::from_millis(500);
/// Starts the disconnect reason when a server's certificate isn't the one pinned for it.
pub const FINGERPRINT_MISMATCH: &str = "the server's certificate doesn't match the pinned fingerprint";
/// The highest security level the identity search will aim for.
pub const MAX_SECURITY_LEVEL: u8 = 64;

/// What the UI needs to show about the local identity. Never includes the secret key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySummary {
    pub uid: String,
    pub nickname: String,
    pub security_level: u8,
    pub avatar: Option<ImageHash>,
    /// Bio, links and banner colour.
    pub profile: UserProfile,
}

impl IdentitySummary {
    /// With an empty profile; the core fills it in from `profile.toml`.
    pub fn of(identity: &Identity, avatar: Option<ImageHash>) -> Self {
        Self {
            uid: identity.uid().to_string(),
            nickname: identity.nickname.clone(),
            security_level: identity.security_level(),
            avatar,
            profile: UserProfile::default(),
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
    /// Gets a server's sign-in link ready to open and waits for the browser to come back from it:
    /// [`ServerEvent::SignInReady`], then [`ServerEvent::SignInBack`]. One at a time per server.
    BeginSignIn {
        server: ServerId,
        url: String,
    },
    /// Stops waiting for the browser.
    CancelSignIn {
        server: ServerId,
    },
    /// Hands `code` in with the next [`Command::Connect`] to that server.
    UseSignInCode {
        server: ServerId,
        code: fireside_proto::sign_in::Code,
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
    /// Makes the saved identity with this UID the active one, keeping the current one saved.
    /// Every connection closes; the UI reconnects on [`Event::IdentitySwitched`].
    SwitchIdentity {
        uid: String,
    },
    /// Saves an identity file or export string (see `Identity::parse`). Strings carry no
    /// nickname, so they get `nickname`. Importing one you already have keeps whichever copy has
    /// the higher security level.
    ImportIdentity {
        text: String,
        nickname: String,
    },
    /// Saves an identity brought back from a server, given as an identity file, with the picture
    /// and profile it had there. One that's already here is left as it is.
    RestoreIdentity {
        text: String,
        avatar: Option<ImageHash>,
        profile: UserProfile,
    },
    /// Generates a new identity at the default security level and saves it, without switching.
    CreateIdentity {
        nickname: String,
    },
    /// Deletes a saved identity for good. The active one can't be deleted.
    DeleteIdentity {
        uid: String,
    },
    /// Changes the nickname everywhere, including servers you're connected to.
    SetNickname(String),
    /// Sets (or with `None` clears) the profile picture everywhere. PNG, JPEG, WebP or GIF, at
    /// most 512 KB.
    SetAvatar(Option<Vec<u8>>),
    /// Validates and caches an image (e.g. a new server icon) so servers can ask for it. The
    /// UI computes the hash itself with `fireside_proto::image::validate`.
    StoreImage(Vec<u8>),
    /// The UI let go of these images to save memory and is drawing them again. Each one the
    /// cache still has, or a server sends again, comes back as [`Event::ImageReady`].
    WantImages(Vec<ImageHash>),
    /// Mute and deafen apply to every server at once, like Discord.
    SetVoiceState {
        self_mute: bool,
        self_deaf: bool,
    },
    /// Transmit mode, voice activity threshold (dBFS) and devices (from
    /// [`Event::AudioDevices`]; `None` is the system default microphone and the default
    /// communications output). Changed devices reopen at once.
    SetAudio {
        mode: store::VoiceMode,
        vad_threshold_db: f32,
        input_device: Option<AudioDevice>,
        output_device: Option<AudioDevice>,
    },
    /// Microphone and speaker volume, 0.0 to 2.0 (1.0 unchanged).
    SetVolumes {
        input: f32,
        output: f32,
    },
    /// Takes what the speakers play, and background noise, out of the microphone. Changes a call
    /// in progress without interrupting it.
    SetMicCleanup {
        echo_cancellation: bool,
        noise_suppression: NoiseSuppression,
    },
    /// Whether the graphics card may encode the video you send (it may until told otherwise).
    /// Streams already running follow without stopping.
    SetHardwareEncoding(bool),
    /// The same for decoding the video you watch.
    SetHardwareDecoding(bool),
    /// Push-to-talk key pressed (`true`) or released. Only matters in push-to-talk mode.
    PushToTalk(bool),
    /// Local mute and playback volume (0.0 to 2.0) for one person on every server, by UID.
    SetLocalUser {
        uid: String,
        muted: bool,
        volume: f32,
    },
    /// Answered with [`Event::AudioDevices`].
    ListAudioDevices,
    /// Plays the chime for someone mentioning you, in or out of voice.
    PlayMentionCue,
    /// Plays a soundboard clip (by its hash, see `fireside_proto::Sound::clip`) to you alone, to
    /// hear what it sounds like. Nothing plays until the clip has arrived from the server.
    PreviewSound(ImageHash),
    /// While on, [`Event::VoiceStats`] reports the voice connection every second.
    WatchVoiceStats(bool),
    /// While on, the microphone stays open and [`Event::InputLevel`] reports its level (for a
    /// settings-page meter), even outside voice channels.
    MonitorInputLevel(bool),
    /// While on and [`Command::MonitorInputLevel`] is too, plays your microphone on your own
    /// speakers as others would hear it. It isn't sent anywhere.
    HearMicrophone(bool),
    /// Looks for a newer release on GitHub. Automatic checks (`manual: false`) stay quiet unless
    /// they find something.
    CheckForUpdate {
        manual: bool,
    },
    /// Turns the hourly update check on or off.
    SetAutoUpdateCheck(bool),
    /// Downloads and installs the release found by the last check.
    InstallUpdate,
    /// Fetches an image linked from a chat message (see [`link_images`] for the limits). Answered
    /// with [`Event::LinkImage`]. Fetching reveals your IP address to the link's host, so only
    /// send this when the user allows it.
    FetchLinkImage {
        url: String,
    },
    /// Drops queued [`Command::FetchLinkImage`]s for these URLs that haven't started (e.g. when
    /// automatic loading is turned off). They're never answered.
    CancelLinkImages {
        urls: Vec<String>,
    },
    /// Sets the bio, links and banner colour everywhere, including servers you're connected to.
    /// Refused with [`Event::Error`] unless it passes `fireside_proto::profile::clean_profile`.
    SetProfileDetails(UserProfile),
    /// A page of GIFs from KLIPY, for a server that offered GIF search. Answered with
    /// [`Event::Gifs`], unless a newer request supersedes it first. Searching shows KLIPY your IP
    /// address and the search text, so only send this when the user allows it.
    SearchGifs(gifs::Request),
    /// Tells KLIPY a GIF from a search was sent (`query` empty for trending).
    GifSent {
        search: fireside_proto::gifs::GifSearch,
        slug: String,
        query: String,
    },
    /// Answered with [`Event::ScreenSources`], then an [`Event::ScreenThumbnail`] per source.
    #[cfg(not(web))]
    ListScreenSources,
    /// Answered with [`Event::Cameras`].
    #[cfg(not(web))]
    ListCameras,
    /// Sends a screen, window or camera in your voice channel on `server` as `stream`, replacing
    /// whatever that stream showed (and ending your streams on other servers). With `preview`,
    /// copies of the pictures go there too, the same way round as they're sent: your self-view. `run`
    /// comes back in everything said about it.
    #[cfg(not(web))]
    StartVideo {
        run: video::RunId,
        server: ServerId,
        stream: StreamId,
        target: video::VideoTarget,
        fps: u32,
        resolution: video::Resolution,
        /// Flips a camera for everyone, `preview` included. Can change while it's on. Nothing to
        /// screens and windows.
        mirrored: video::Mirrored,
        preview: Option<video::SelfView>,
        /// Send the shared application's sound too, to the people watching. Only for windows, and
        /// only where the server takes it; [`Event::Sharing`] says what became of it.
        sound: bool,
    },
    /// Stops sending a stream's sound; its picture goes on.
    #[cfg(not(web))]
    StopStreamSound {
        stream: StreamId,
    },
    #[cfg(not(web))]
    StopVideo {
        stream: StreamId,
    },
    /// Starts receiving one of `session`'s streams on `server`; decoded pictures go to `output`
    /// on the decoder thread. [`Event::WatchStats`] reports on it every second.
    WatchVideo {
        server: ServerId,
        session: SessionId,
        stream: StreamId,
        output: video::VideoOutput,
        /// Your volume for its sound, apart from that person's voice.
        volume: store::LocalUser,
    },
    /// Changes your volume for a stream you're watching.
    SetStreamVolume {
        server: ServerId,
        session: SessionId,
        stream: StreamId,
        volume: store::LocalUser,
    },
    UnwatchVideo {
        server: ServerId,
        session: SessionId,
        stream: StreamId,
    },
    /// Shows a camera that isn't on, as it would be sent, for the camera picker; `None` turns it off again.
    /// Fails with [`Event::CameraPreviewFailed`].
    #[cfg(not(web))]
    PreviewCamera(Option<(video::CameraId, video::Mirrored, video::VideoOutput)>),
    /// Direct messages.
    Dm(dm::DmCommand),
    /// Files attached to messages.
    File(files::FileCommand),
    /// Recording and playing voice messages.
    VoiceMessage(voice_messages::VoiceMessageCommand),
}

#[derive(Debug, Clone)]
pub enum Event {
    Identity(IdentitySummary),
    /// The active identity's picture and profile details, which couldn't be read at startup.
    ProfileRead {
        avatar: Option<ImageHash>,
        profile: UserProfile,
    },
    /// The saved identities you could switch to (not the active one), sorted by nickname. Sent
    /// at the end of startup and whenever the list changes.
    SavedIdentities(Vec<IdentitySummary>),
    /// The active identity changed (after its [`Event::Identity`]). Every connection was
    /// closed, so reconnect.
    IdentitySwitched,
    /// An identity was imported or created and saved.
    IdentityAdded(IdentitySummary),
    /// A copy of the active identity at this higher level was imported and saved (after its
    /// [`Event::Identity`]).
    IdentityRaised(u8),
    /// The saved identity with this UID was deleted. The list without it comes next.
    IdentityDeleted(String),
    Server {
        server: ServerId,
        event: ServerEvent,
    },
    Update(UpdateEvent),
    Improve(ImproveEvent),
    /// Image bytes are available for `hash` (an avatar, server icon or emoji). Sent once per
    /// hash, and again when asked for with [`Command::WantImages`].
    ImageReady {
        hash: ImageHash,
        bytes: Arc<[u8]>,
    },
    /// Something the user asked for failed, outside any one server.
    Error(String),
    /// Answer to [`Command::ListAudioDevices`].
    AudioDevices {
        inputs: Vec<AudioDevice>,
        outputs: Vec<AudioDevice>,
    },
    /// Microphone levels in dBFS (-100 is silence), about 16 times a second while
    /// [`Command::MonitorInputLevel`] is on.
    InputLevel {
        /// What would be sent, after echo and noise are taken out and the volume applied.
        db: f32,
        /// What the device delivered.
        raw_db: f32,
    },
    /// You started or stopped transmitting (for a speaking ring around your own avatar).
    LocalSpeaking(bool),
    /// The speakers couldn't be opened or stopped working. Reported once per failure; the core
    /// keeps retrying while the device is needed, and everything else keeps working.
    AudioError(String),
    /// The same for the microphone.
    MicError(String),
    /// Strong noise suppression stopped: this computer can't keep up with it, or else it broke or
    /// couldn't be loaded. It's on standard until the next [`Command::SetMicCleanup`] that asks for
    /// strong. The setting stays as it was.
    StrongSuppressionStopped {
        too_slow: bool,
    },
    /// The voice connection's numbers, every second while [`Command::WatchVoiceStats`] is on.
    /// `None` while you're not in a voice channel.
    VoiceStats(Option<VoiceStats>),
    /// Answer to [`Command::FetchLinkImage`]: the image bytes (checked to be PNG, JPEG, WebP or
    /// GIF), or why not.
    LinkImage {
        url: String,
        result: Result<Arc<[u8]>, String>,
    },
    /// Answer to [`Command::SearchGifs`] with the same `seq`.
    Gifs {
        server: ServerId,
        seq: u64,
        result: Result<gifs::GifPage, String>,
    },
    /// Answer to [`Command::ListScreenSources`]: monitors, then windows.
    #[cfg(not(web))]
    ScreenSources(Result<Vec<video::CaptureSource>, String>),
    /// A preview for one of the [`Event::ScreenSources`].
    #[cfg(not(web))]
    ScreenThumbnail {
        id: video::SourceId,
        thumbnail: video::Thumbnail,
    },
    /// Answer to [`Command::ListCameras`].
    #[cfg(not(web))]
    Cameras(Result<Vec<video::CameraDevice>, String>),
    /// [`Command::PreviewCamera`]'s first picture is in its output. Until then the camera picker
    /// shows a placeholder instead of the picture, so nothing else would bring it on screen.
    #[cfg(not(web))]
    CameraPreviewStarted {
        camera: video::CameraId,
    },
    /// [`Command::PreviewCamera`] couldn't open the camera.
    #[cfg(not(web))]
    CameraPreviewFailed {
        camera: video::CameraId,
        reason: String,
    },
    /// One of your streams, every second while it runs.
    #[cfg(not(web))]
    Sharing(video::SharingStatus),
    /// One of your streams ended. `reason` is set when you didn't stop it yourself.
    #[cfg(not(web))]
    VideoEnded {
        run: video::RunId,
        server: ServerId,
        stream: StreamId,
        reason: Option<String>,
    },
    /// A stream you're watching, every second.
    WatchStats {
        server: ServerId,
        session: SessionId,
        stream: StreamId,
        stats: video::WatchStats,
    },
    /// A stream you're watching can't be shown in this browser, and why.
    #[cfg(web)]
    WatchFailed {
        server: ServerId,
        session: SessionId,
        stream: StreamId,
        reason: String,
    },
    /// Direct messages.
    Dm(dm::DmEvent),
    /// Files being sent or fetched.
    File(files::FileEvent),
    /// Voice messages being recorded or played.
    VoiceMessage(voice_messages::VoiceMessageEvent),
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
    /// The check failed.
    Failed(String),
    /// The release found last couldn't be installed. [`Command::InstallUpdate`] tries it again.
    InstallFailed(String),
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
        /// The server's protocol version. Offer only features it has (see fireside-proto's docs
        /// on mixed versions).
        version: u32,
        session: SessionId,
        info: ServerInfo,
        /// Every role on the server, `@everyone` included.
        roles: Vec<Role>,
        channels: Vec<Channel>,
        users: Vec<UserInfo>,
        categories: Vec<Category>,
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
    /// Open this in the person's browser, for them to sign in.
    SignInReady {
        url: String,
    },
    /// The browser is back from there, or won't be.
    SignInBack(sign_in::Answer),
    Disconnected {
        reason: String,
    },
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// Cheap to clone; sending never blocks.
#[derive(Clone)]
pub struct CoreHandle {
    tx: mpsc::UnboundedSender<Command>,
    /// Disconnected once the core has ended.
    #[cfg(not(web))]
    ended: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
}

impl CoreHandle {
    pub fn send(&self, command: Command) {
        // Only fails after the core thread has exited, i.e. during shutdown.
        let _ = self.tx.send(command);
    }

    /// Ends the core, if this is its only handle, and waits a moment for every server to have heard
    /// what was sent before. Not for long: servers that are out of reach don't hold it up, and those
    /// that don't answer do for about a second.
    #[cfg(not(web))]
    pub fn finish(self) {
        drop(self.tx);
        let _ = self.ended.lock().unwrap().recv_timeout(Duration::from_millis(1500));
    }

    /// A handle with no core behind it: its commands queue up in the receiver. For tests of
    /// what the app asks for.
    pub fn detached() -> (Self, mpsc::UnboundedReceiver<Command>) {
        let (tx, rx) = mpsc::unbounded_channel();
        #[cfg(not(web))]
        let ended = Arc::new(Mutex::new(std::sync::mpsc::channel().1));
        let core = Self {
            tx,
            #[cfg(not(web))]
            ended,
        };
        (core, rx)
    }
}

pub struct CoreConfig {
    pub identity: Identity,
    pub paths: Paths,
    pub auto_update_check: bool,
    /// Initial mute and deafen, sent to each server after connecting.
    pub self_mute: bool,
    pub self_deaf: bool,
    /// Initial audio settings. `Default::default()` means voice activity at -50 dBFS on the
    /// system default devices.
    pub audio: AudioConfig,
}

/// State connections read while they run.
pub(crate) struct Shared {
    pub identity: RwLock<Identity>,
    pub profile: Mutex<Profile>,
    /// No keyboard or mouse input for [`fireside_proto::IDLE_AFTER_SECS`]. Every server is told
    /// (with `ClientMsg::SetIdle`) when it changes, and right after connecting while it's set.
    pub idle: std::sync::atomic::AtomicBool,
    pub images: Images,
    pub paths: Paths,
    pub sink: Sink,
    /// The audio engine and voice routing.
    pub audio: voice::Voice,
    /// Video: the streams you send and the ones you watch.
    pub video: Arc<video::Video>,
    /// Direct message history and delivery.
    pub dms: dm::Dms,
    /// Files being sent and fetched.
    pub files: files::Files,
}

impl Shared {
    pub fn summary(&self) -> IdentitySummary {
        let (avatar, profile) = {
            let p = self.profile.lock().unwrap();
            (p.avatar_hash(), p.card.clone())
        };
        IdentitySummary { profile, ..IdentitySummary::of(&self.identity.read().unwrap(), avatar) }
    }

    /// The `SetProfile` message matching the current identity, avatar and profile details.
    pub fn profile_msg(&self) -> ClientMsg {
        let (avatar, profile) = {
            let p = self.profile.lock().unwrap();
            (p.avatar_hash(), p.card.clone())
        };
        ClientMsg::SetProfile { nickname: self.identity.read().unwrap().nickname.clone(), avatar, profile }
    }

    /// Tells the UI which identities it could switch to, and shows their pictures.
    fn send_saved(&self) {
        let active = self.identity.read().unwrap().uid();
        let saved = store::list_saved_identities(&self.paths, active);
        let list = saved
            .iter()
            .map(|s| {
                let avatar = s.profile.avatar_hash();
                if let Some(hash) = avatar {
                    self.images.announce_local(hash);
                }
                IdentitySummary::of(&s.identity, avatar)
            })
            .collect();
        (self.sink)(Event::SavedIdentities(list));
    }

    /// Swaps the active identity and its profile for a saved one, keeping the old one saved.
    /// Returns whether anything changed.
    fn switch_identity(&self, uid: &str) -> anyhow::Result<bool> {
        let uid = Uid::parse(uid).context("not a UID")?;
        let mut identity = self.identity.write().unwrap();
        if identity.uid() == uid {
            return Ok(false);
        }
        let mut target =
            store::load_saved_identity(&self.paths, uid)?.context("that identity isn't saved on this device")?;
        target.profile.owner = Some(uid.to_string());
        self.read_late(identity.uid())?;
        let mut profile = self.profile.lock().unwrap();
        // Save the current one first, so stopping part-way leaves a copy of both on disk.
        let switched = store::save_saved_identity(&self.paths, &identity, &profile)
            .and_then(|()| store::save_identity(&target.identity, &self.paths.identity()));
        if let Err(e) = switched {
            // Versions that don't look at whose profile.toml is would go back to this copy.
            if let Err(e) = store::delete_saved_identity(&self.paths, identity.uid()) {
                tracing::warn!("removing the saved copy of the active identity: {e:#}");
            }
            return Err(e);
        }
        // identity.toml decides who you are from here on, so carry on whatever happens next. The
        // saved copy stays until profile.toml matches; startup finishes the job if it doesn't.
        match target.profile.save(&self.paths.profile()) {
            Ok(()) => {
                if let Err(e) = store::delete_saved_identity(&self.paths, uid) {
                    tracing::warn!("removing the saved copy of the new active identity: {e:#}");
                }
            }
            Err(e) => tracing::error!("saving the profile after switching identities: {e:#}"),
        }
        // Under the identity lock, so nothing uses one identity's key with the other's DMs.
        self.dms.switch(self.paths.dms(uid));
        *identity = target.identity;
        *profile = target.profile;
        Ok(true)
    }

    /// Saves an imported identity. Returns it, or `None` if it was the active one at a higher
    /// level (which then takes the better counter).
    fn import_identity(&self, text: &str, nickname: &str) -> anyhow::Result<Option<IdentitySummary>> {
        let mut new = Identity::parse(text, nickname).map_err(|_| anyhow::anyhow!("that isn't a Fireside identity"))?;
        new.nickname = fireside_proto::clean_nickname(&new.nickname).unwrap_or_else(|| nickname.to_owned());
        {
            let mut active = self.identity.write().unwrap();
            if active.uid() == new.uid() {
                let mut raised = active.clone();
                anyhow::ensure!(raised.adopt_counter(new.counter()), "you're already using that identity");
                store::save_identity(&raised, &self.paths.identity())?;
                *active = raised;
                return Ok(None);
            }
        }
        let saved = match store::load_saved_identity(&self.paths, new.uid())? {
            Some(mut saved) => {
                anyhow::ensure!(
                    saved.identity.adopt_counter(new.counter()),
                    "that identity is already saved on this device"
                );
                saved
            }
            None => {
                let profile = store::load_saved_profile(&self.paths, new.uid())?.unwrap_or_default();
                store::SavedIdentity { identity: new, profile }
            }
        };
        store::save_saved_identity(&self.paths, &saved.identity, &saved.profile)?;
        Ok(Some(IdentitySummary::of(&saved.identity, saved.profile.avatar_hash())))
    }

    fn restore_identity(&self, text: &str, avatar: Option<ImageHash>, card: &UserProfile) -> anyhow::Result<()> {
        let mut identity = Identity::parse(text, "")?;
        let uid = identity.uid();
        if self.identity.read().unwrap().uid() == uid || store::load_saved_identity(&self.paths, uid)?.is_some() {
            return Ok(());
        }
        identity.nickname =
            fireside_proto::clean_nickname(&identity.nickname).unwrap_or_else(|| store::DEFAULT_NICKNAME.to_owned());
        let profile = store::load_saved_profile(&self.paths, uid)?.unwrap_or_else(|| Profile {
            avatar: avatar.as_ref().map(fireside_proto::image::to_hex),
            // It's a server's word for it.
            card: fireside_proto::profile::clean_profile(card).unwrap_or_default(),
            ..Profile::default()
        });
        store::save_saved_identity(&self.paths, &identity, &profile)
    }

    /// Reads the profile of the active identity, `uid`, if it couldn't be read before, so that
    /// nothing is saved over what's in there. Returns whether that found details the UI didn't
    /// have, which it's now told.
    fn read_late(&self, uid: Uid) -> anyhow::Result<bool> {
        let mut profile = self.profile.lock().unwrap();
        if profile.owner.is_some() {
            return Ok(false);
        }
        let (read, damaged) = store::load_active_profile(&self.paths, uid)?;
        *profile = read;
        if damaged {
            (self.sink)(Event::Error(PROFILE_DAMAGED.into()));
        }
        let avatar = profile.avatar_hash();
        if let Some(avatar) = avatar {
            self.images.announce_local(avatar);
        }
        (self.sink)(Event::ProfileRead { avatar, profile: profile.card.clone() });
        Ok(!profile.card.is_empty())
    }

    /// Changes the profile of the active identity, `uid`, if the change can be saved.
    fn change_profile(&self, uid: Uid, change: impl FnOnce(&mut Profile)) -> anyhow::Result<()> {
        self.read_late(uid)?;
        let mut profile = self.profile.lock().unwrap();
        let mut changed = profile.clone();
        change(&mut changed);
        changed.save(&self.paths.profile())?;
        *profile = changed;
        Ok(())
    }

    /// Changes the active identity's nickname, if that can be saved.
    fn change_nickname(&self, nickname: String) -> anyhow::Result<()> {
        let mut identity = self.identity.write().unwrap();
        let mut changed = identity.clone();
        changed.nickname = nickname;
        store::save_identity(&changed, &self.paths.identity())?;
        *identity = changed;
        Ok(())
    }

    /// Tells the UI who you are after changing `what`, and why if it couldn't be saved. Returns
    /// whether it was.
    fn changed(&self, what: &str, saved: anyhow::Result<()>) -> bool {
        (self.sink)(Event::Identity(self.summary()));
        if let Err(e) = &saved {
            (self.sink)(Event::Error(format!("Couldn't save your {what}: {e:#}")));
        }
        saved.is_ok()
    }

    /// The search found a better counter for the identity with this key.
    fn raise_identity(&self, public_key: &[u8; 32], counter: u64) {
        let mut identity = self.identity.write().unwrap();
        // Only keep it if the identity wasn't swapped meanwhile.
        if identity.public_key() != *public_key || !identity.adopt_counter(counter) {
            return;
        }
        let saved = store::save_identity(&identity, &self.paths.identity());
        drop(identity);
        self.changed("identity's new level", saved);
    }

    /// The search ended: the next one goes on from `counter`.
    fn search_from_here(&self, uid: Uid, counter: u64) {
        if let Err(e) = self.change_profile(uid, |profile| profile.search_from = counter) {
            (self.sink)(Event::Error(format!("Couldn't save how far the search for a better level got: {e:#}")));
        }
    }
}

/// Starts the core on the page's event loop.
#[cfg(web)]
pub fn start(config: CoreConfig, sink: impl Fn(Event) + Send + Sync + 'static) -> CoreHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let sink: Sink = Arc::new(sink);
    wasm_bindgen_futures::spawn_local(run(config, sink, rx));
    CoreHandle { tx }
}

/// Starts the core on a background thread.
#[cfg(not(web))]
pub fn start(config: CoreConfig, sink: impl Fn(Event) + Send + Sync + 'static) -> CoreHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let sink: Sink = Arc::new(sink);
    let (running, ended) = std::sync::mpsc::channel();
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
            // Before the runtime goes, which waits for work that can't be stopped.
            drop(running);
        })
        .expect("spawn core thread");
    CoreHandle { tx, ended: Arc::new(Mutex::new(ended)) }
}

async fn run(config: CoreConfig, sink: Sink, mut rx: mpsc::UnboundedReceiver<Command>) {
    let uid = config.identity.uid();
    let (profile, damaged) = store::load_active_profile(&config.paths, uid).unwrap_or_else(|e| {
        sink(Event::Error(format!("Couldn't load your profile, so it's empty for now: {e:#}")));
        Default::default()
    });
    if damaged {
        sink(Event::Error(PROFILE_DAMAGED.into()));
    }
    store::migrate_dms(&config.paths, uid);
    let avatar = profile.avatar_hash();
    // The browser's audio engine lives on the page's one thread, so there `Shared` isn't `Send`.
    #[cfg_attr(web, allow(clippy::arc_with_non_send_sync))]
    let audio = voice::Voice::start(
        &config.audio,
        (config.self_mute, config.self_deaf),
        sink.clone(),
        store::ImageStore::sounds(config.paths.sounds()),
    );
    #[cfg_attr(web, allow(clippy::arc_with_non_send_sync))]
    let shared = Arc::new(Shared {
        #[cfg(not(web))]
        video: video::Video::new(sink.clone(), audio.audio.stream_sounds(), audio.passed_on.clone()),
        #[cfg(web)]
        video: video::Video::new(sink.clone(), audio.audio.stream_sounds()),
        identity: RwLock::new(config.identity),
        idle: Default::default(),
        images: Images::new(store::ImageStore::new(config.paths.images()), sink.clone()),
        profile: Mutex::new(profile),
        audio,
        dms: dm::Dms::load(config.paths.dms(uid), sink.clone()),
        files: Default::default(),
        paths: config.paths,
        sink: sink.clone(),
    });
    if let Some(avatar) = avatar {
        shared.images.announce_local(avatar);
    }
    sink(Event::Identity(shared.summary()));
    shared.dms.startup(&shared.images);
    dm::spawn_retry(shared.clone());
    #[cfg(not(web))]
    dm::spawn_folding(shared.clone());
    shared.send_saved();

    let mut connections: HashMap<ServerId, conn::Handle> = HashMap::new();
    // Browsers that are off signing in, and what they came back with.
    let mut signing_in: HashMap<ServerId, rt::Task> = HashMap::new();
    let mut sign_in_codes: HashMap<ServerId, fireside_proto::sign_in::Code> = HashMap::new();
    #[cfg(not(web))]
    let available: Arc<Mutex<Option<update::Release>>> = Arc::default();
    let installed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut auto_update = config.auto_update_check;
    let improving: Arc<Mutex<Option<Arc<SearchProgress>>>> = Arc::default();
    // The UI runs the startup check itself; the ticker covers every hour after that.
    let mut ticker = rt::Interval::starting_at(Instant::now() + UPDATE_INTERVAL, UPDATE_INTERVAL);
    let mut watching_stats = false;
    let mut stats_ticker = rt::Interval::new(voice::STATS_EVERY);
    let mut idle_ticker = rt::Interval::new(IDLE_CHECK_INTERVAL);
    let mut link_images = link_images::LinkImages::new(sink.clone());
    let gif_search = gifs::Gifs::new(sink.clone());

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
            _ = stats_ticker.tick(), if watching_stats => {
                sink(Event::VoiceStats(shared.audio.stats()));
                continue;
            }
            // Only where idleness can be read: elsewhere every tick would be wasted.
            _ = idle_ticker.tick(), if cfg!(windows) => {
                if let Some(idle) = idle::system_idle().map(idle::is_idle)
                    && shared.idle.swap(idle, Ordering::Relaxed) != idle
                {
                    tracing::debug!(idle, "input idleness changed");
                    broadcast(&connections, ClientMsg::SetIdle { idle });
                }
                continue;
            }
        };
        match command {
            Command::Connect { server, address, fingerprint, privilege_key } => {
                if let Some(old) = connections.remove(&server) {
                    old.close();
                }
                let sign_in = sign_in_codes.remove(&server);
                let params = conn::Params { server, address, fingerprint, privilege_key, sign_in };
                connections.insert(server, conn::spawn(params, shared.clone()));
            }
            Command::Disconnect { server } => {
                if let Some(old) = connections.remove(&server) {
                    old.close();
                    // A closed connection doesn't report its own end.
                    let reason = "disconnected".to_owned();
                    (shared.sink)(Event::Server { server, event: ServerEvent::Disconnected { reason } });
                }
            }
            Command::BeginSignIn { server, url } => {
                if let Some(old) = signing_in.insert(server, sign_in::begin(server, url, sink.clone())) {
                    old.abort();
                }
            }
            Command::CancelSignIn { server } => {
                if let Some(old) = signing_in.remove(&server) {
                    old.abort();
                }
            }
            Command::UseSignInCode { server, code } => {
                sign_in_codes.insert(server, code);
            }
            Command::Send { server, msg } => {
                if let Some(c) = connections.get(&server) {
                    c.send(msg);
                }
            }
            Command::ImproveIdentity { target } => start_improving(&shared, &improving, target),
            Command::StopImproving => stop_improving(&improving),
            Command::SwitchIdentity { uid } => match shared.switch_identity(&uid) {
                Ok(false) => {}
                Ok(true) => {
                    // The search belongs to the old key; it'd only burn CPU now.
                    stop_improving(&improving);
                    shared.files.stop_all();
                    // Servers know you by the identity you signed in with.
                    for (_, c) in connections.drain() {
                        c.close();
                    }
                    signing_in.drain().for_each(|(_, waiting)| waiting.abort());
                    sign_in_codes.clear();
                    let avatar = shared.profile.lock().unwrap().avatar_hash();
                    if let Some(avatar) = avatar {
                        shared.images.announce_local(avatar);
                    }
                    sink(Event::Identity(shared.summary()));
                    shared.send_saved();
                    sink(Event::IdentitySwitched);
                    shared.dms.startup(&shared.images);
                }
                Err(e) => sink(Event::Error(format!("Couldn't switch identities: {e:#}"))),
            },
            Command::ImportIdentity { text, nickname } => match shared.import_identity(&text, &nickname) {
                Ok(Some(added)) => {
                    sink(Event::IdentityAdded(added));
                    shared.send_saved();
                }
                Ok(None) => {
                    let me = shared.summary();
                    let level = me.security_level;
                    sink(Event::Identity(me));
                    sink(Event::IdentityRaised(level));
                }
                Err(e) => sink(Event::Error(format!("Couldn't import the identity: {e:#}"))),
            },
            Command::RestoreIdentity { text, avatar, profile } => {
                match shared.restore_identity(&text, avatar, &profile) {
                    Ok(()) => shared.send_saved(),
                    Err(e) => sink(Event::Error(format!("Couldn't save the identity: {e:#}"))),
                }
            }
            Command::CreateIdentity { nickname } => {
                let nickname =
                    fireside_proto::clean_nickname(&nickname).unwrap_or_else(|| store::DEFAULT_NICKNAME.to_owned());
                let created = Identity::generate(nickname).map_err(anyhow::Error::from).and_then(|identity| {
                    store::save_saved_identity(&shared.paths, &identity, &Profile::default())?;
                    Ok(identity)
                });
                match created {
                    Ok(identity) => {
                        sink(Event::IdentityAdded(IdentitySummary::of(&identity, None)));
                        shared.send_saved();
                    }
                    Err(e) => sink(Event::Error(format!("Couldn't create an identity: {e:#}"))),
                }
            }
            Command::DeleteIdentity { uid } => {
                let deleted = Uid::parse(&uid).context("not a UID").and_then(|uid| {
                    anyhow::ensure!(uid != shared.identity.read().unwrap().uid(), "it's the one you're using");
                    store::forget_identity(&shared.paths, uid)
                });
                match deleted {
                    Ok(()) => sink(Event::IdentityDeleted(uid)),
                    Err(e) => sink(Event::Error(format!("Couldn't delete the identity: {e:#}"))),
                }
                shared.send_saved();
            }
            Command::SetNickname(nickname) => {
                let Some(nickname) = fireside_proto::clean_nickname(&nickname) else { continue };
                let saved = shared.change_nickname(nickname);
                if shared.changed("nickname", saved) {
                    broadcast(&connections, shared.profile_msg());
                }
            }
            Command::SetAvatar(bytes) => {
                let hash = match bytes.map(|b| shared.images.store_local(&b)).transpose() {
                    Ok(hash) => hash,
                    Err(e) => {
                        sink(Event::Error(format!("couldn't use that picture: {e:#}")));
                        continue;
                    }
                };
                let uid = shared.identity.read().unwrap().uid();
                let avatar = hash.as_ref().map(fireside_proto::image::to_hex);
                let saved = shared.change_profile(uid, |profile| profile.avatar = avatar);
                if shared.changed("picture", saved) {
                    broadcast(&connections, shared.profile_msg());
                }
            }
            Command::SetProfileDetails(details) => {
                let details = match fireside_proto::profile::clean_profile(&details) {
                    Ok(details) => details,
                    Err(e) => {
                        sink(Event::Error(format!("Couldn't save your profile: {e}.")));
                        continue;
                    }
                };
                let uid = shared.identity.read().unwrap().uid();
                let saved = shared.read_late(uid).and_then(|found| {
                    // They were filled in without seeing what was there.
                    anyhow::ensure!(!found, "it could only be read just now. Check it, then save again.");
                    shared.change_profile(uid, |profile| profile.card = details)
                });
                shared.changed("profile", saved);
                // Even if it wasn't saved: what was only read now is news to servers too.
                broadcast(&connections, shared.profile_msg());
            }
            Command::StoreImage(bytes) => {
                if let Err(e) = shared.images.store_local(&bytes) {
                    sink(Event::Error(format!("couldn't use that picture: {e:#}")));
                }
            }
            Command::WantImages(hashes) => {
                let shared = shared.clone();
                rt::spawn_blocking(move || hashes.into_iter().for_each(|hash| shared.images.reload(hash)));
            }
            Command::SetVoiceState { self_mute, self_deaf } => {
                // Stop transmitting first: the end-of-burst datagram must reach the server
                // before the mute, or the server drops it and speaking indicators linger.
                shared.audio.set_self_voice(self_mute, self_deaf);
                broadcast(&connections, ClientMsg::SetVoiceState { self_mute, self_deaf });
            }
            Command::SetAudio { mode, vad_threshold_db, input_device, output_device } => {
                shared.audio.audio.set_mode(voice::transmit_mode(mode), vad_threshold_db);
                shared.audio.audio.set_devices(input_device, output_device);
            }
            Command::SetVolumes { input, output } => shared.audio.audio.set_volumes(input, output),
            Command::SetMicCleanup { echo_cancellation, noise_suppression } => {
                shared.audio.audio.set_cleanup(echo_cancellation, noise_suppression);
            }
            Command::SetHardwareEncoding(on) => video::set_hardware_encoding(on),
            Command::SetHardwareDecoding(on) => video::set_hardware_decoding(on),
            Command::PushToTalk(pressed) => shared.audio.audio.set_push_to_talk(pressed),
            Command::SetLocalUser { uid, muted, volume } => {
                shared.audio.audio.set_local_user(uid, voice::local_user(store::LocalUser { muted, volume }));
            }
            Command::ListAudioDevices => shared.audio.audio.list_devices(),
            Command::PlayMentionCue => shared.audio.audio.play_cue(fireside_audio::Cue::Mention),
            Command::PreviewSound(clip) => shared.audio.preview_sound(clip),
            Command::MonitorInputLevel(on) => shared.audio.audio.set_monitor(on),
            Command::HearMicrophone(on) => shared.audio.audio.set_hear(on),
            Command::VoiceMessage(command) => voice_messages::run(command, &shared.audio.audio),
            Command::WatchVoiceStats(on) => {
                if on && !watching_stats {
                    stats_ticker.reset_immediately();
                }
                watching_stats = on;
            }
            Command::SetAutoUpdateCheck(on) => auto_update = on,
            // A page always runs the build its site serves.
            #[cfg(web)]
            Command::CheckForUpdate { manual } => {
                if manual {
                    sink(Event::Update(UpdateEvent::UpToDate));
                }
            }
            #[cfg(web)]
            Command::InstallUpdate => {}
            #[cfg(not(web))]
            Command::CheckForUpdate { manual } => {
                let (sink, available) = (sink.clone(), available.clone());
                if manual {
                    sink(Event::Update(UpdateEvent::Checking));
                }
                tokio::task::spawn_blocking(move || {
                    let event = match update::check(update::CLIENT) {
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
            #[cfg(not(web))]
            Command::ListScreenSources => {
                let sink = sink.clone();
                tokio::task::spawn_blocking(move || list_screen_sources(&sink));
            }
            #[cfg(not(web))]
            Command::ListCameras => {
                let sink = sink.clone();
                tokio::task::spawn_blocking(move || sink(Event::Cameras(fireside_video::camera::list())));
            }
            // In order on the video worker, so a quick Unwatch can't overtake its Watch. A Stop
            // needn't wait there for a camera to open.
            #[cfg(not(web))]
            Command::StartVideo { run, server, stream, target, fps, resolution, mirrored, preview, sound } => {
                shared.video.want(stream, run);
                let (video, sink) = (shared.video.clone(), sink.clone());
                shared.video.in_order(move || {
                    if let Err(e) = video.start(run, server, stream, target, fps, resolution, mirrored, preview, sound)
                    {
                        sink(Event::VideoEnded { run, server, stream, reason: Some(e) });
                    }
                });
            }
            #[cfg(not(web))]
            Command::StopVideo { stream } => shared.video.stop(stream),
            #[cfg(not(web))]
            Command::StopStreamSound { stream } => shared.video.stop_sound(stream),
            Command::WatchVideo { server, session, stream, output, volume } => {
                let video = shared.video.clone();
                shared.video.in_order(move || video.watch(server, (session, stream), output, volume));
            }
            Command::SetStreamVolume { server, session, stream, volume } => {
                let video = shared.video.clone();
                shared.video.in_order(move || video.set_volume(server, (session, stream), volume));
            }
            Command::UnwatchVideo { server, session, stream } => {
                let video = shared.video.clone();
                shared.video.in_order(move || video.unwatch(server, (session, stream)));
            }
            #[cfg(not(web))]
            Command::PreviewCamera(camera) => {
                let video = shared.video.clone();
                shared.video.in_order(move || video.preview(camera));
            }
            #[cfg(not(web))]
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
                        Err(e) => UpdateEvent::InstallFailed(format!("{e:#}")),
                    };
                    sink(Event::Update(event));
                });
            }
            Command::FetchLinkImage { url } => link_images.fetch(url),
            Command::CancelLinkImages { urls } => link_images.cancel(&urls),
            Command::SearchGifs(request) => {
                let customer = gifs::customer_id(&shared.identity.read().unwrap(), &request.search.app_key);
                gif_search.search(request, customer);
            }
            Command::GifSent { search, slug, query } => {
                let customer = gifs::customer_id(&shared.identity.read().unwrap(), &search.app_key);
                gif_search.shared(&search, &slug, &query, customer);
            }
            Command::File(command) => files::command(&shared, command),
            Command::Dm(command) => shared.dms.command(command, &shared.identity.read().unwrap()),
        }
    }
    if let Some(progress) = improving.lock().unwrap().as_ref() {
        progress.stop.store(true, Ordering::Relaxed);
    }
    #[cfg(not(web))]
    {
        let fold = || {
            let shared = shared.clone();
            tokio::task::spawn_blocking(move || shared.dms.fold(Duration::ZERO))
        };
        let last_words = futures_util::future::join_all(connections.into_values().map(conn::Handle::finish));
        // Once right away, as there's little time, and once for what the servers answered since.
        let _ = tokio::join!(last_words, fold());
        let _ = fold().await;
    }
    #[cfg(web)]
    for (_, c) in connections {
        c.close();
    }
}

/// Lists capture sources, then fills in thumbnails one at a time.
#[cfg(not(web))]
fn list_screen_sources(sink: &Sink) {
    /// Thumbnail box in the share picker (2x for high-DPI screens).
    const THUMB: (u32, u32) = (320, 180);
    let sources = fireside_video::capture::list_sources();
    sink(Event::ScreenSources(sources.clone()));
    for source in sources.iter().flatten() {
        if let Some(thumbnail) = fireside_video::capture::thumbnail(source, THUMB.0, THUMB.1) {
            sink(Event::ScreenThumbnail { id: source.id, thumbnail });
        }
    }
}

fn stop_improving(slot: &Mutex<Option<Arc<SearchProgress>>>) {
    if let Some(progress) = slot.lock().unwrap().as_ref() {
        progress.stop.store(true, Ordering::Relaxed);
    }
}

fn broadcast(connections: &HashMap<ServerId, conn::Handle>, msg: ClientMsg) {
    for c in connections.values() {
        c.send(msg.clone());
    }
}

/// Runs the multi-threaded identity search, saving each improvement as it's found and
/// reporting progress twice a second.
#[cfg(not(web))]
fn start_improving(shared: &Arc<Shared>, slot: &Arc<Mutex<Option<Arc<SearchProgress>>>>, target: u8) {
    let target = target.min(MAX_SECURITY_LEVEL);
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
                shared.raise_identity(&public_key, counter);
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
        // Silent once you've switched to another identity: the search is for the old key. The
        // lock is held while reporting, so a report can't follow the switch's events.
        let report_current = || {
            let identity = shared.identity.read().unwrap();
            if identity.public_key() == public_key {
                report(identity.security_level());
            }
        };
        let mut search = search;
        let mut tick = tokio::time::interval(IMPROVE_REPORT_INTERVAL);
        // Report before the search can finish, so the UI has a status for `Finished` to end.
        report_current();
        tick.tick().await; // The first tick is immediate.
        let next = loop {
            tokio::select! {
                next = &mut search => break next,
                _ = tick.tick() => report_current(),
            }
        };
        *slot.lock().unwrap() = None;
        let level = {
            // Held while saving, so a switch can't swap the profile out from under it.
            let identity = shared.identity.read().unwrap();
            if identity.public_key() != public_key {
                return; // The UI dropped this search's status when the identity changed.
            }
            if let Ok(next) = next {
                shared.search_from_here(identity.uid(), next);
            }
            identity.security_level()
        };
        (shared.sink)(Event::Improve(ImproveEvent::Finished { level, reached: level >= target }));
    });
}

/// The browser build's identity search. A page has no threads to spare, so it hashes in short
/// slices on the page's event loop and yields between them, which keeps the page responsive but
/// searches far slower than the desktop app.
#[cfg(web)]
fn start_improving(shared: &Arc<Shared>, slot: &Arc<Mutex<Option<Arc<SearchProgress>>>>, target: u8) {
    /// Counters per slice: several milliseconds of hashing.
    const SLICE: u64 = 1 << 14;
    let target = target.min(MAX_SECURITY_LEVEL);
    let progress = {
        let mut slot = slot.lock().unwrap();
        if slot.is_some() {
            return; // Already running.
        }
        let progress = Arc::new(SearchProgress::default());
        *slot = Some(progress.clone());
        progress
    };
    let (public_key, mut best) = {
        let id = shared.identity.read().unwrap();
        (id.public_key(), id.security_level())
    };
    let mut counter =
        shared.profile.lock().unwrap().search_from.max(shared.identity.read().unwrap().counter().saturating_add(1));
    let started = Instant::now();
    let (shared, slot) = (shared.clone(), slot.clone());
    rt::spawn(async move {
        // Silent once you've switched to another identity: the search is for the old key.
        let report_current = || {
            let identity = shared.identity.read().unwrap();
            if identity.public_key() != public_key {
                return;
            }
            let level = identity.security_level();
            let tried = progress.tried.load(Ordering::Relaxed);
            let secs = started.elapsed().as_secs_f64();
            let rate = if secs > 0.0 { tried as f64 / secs } else { 0.0 };
            let expected_secs = (rate > 0.0 && level < target).then(|| 2f64.powi(target as i32) / rate);
            (shared.sink)(Event::Improve(ImproveEvent::Progress { level, target, tried, rate, expected_secs }));
        };
        report_current();
        let mut reported = Instant::now();
        while best < target && !progress.stop.load(Ordering::Relaxed) {
            for c in counter..counter.saturating_add(SLICE) {
                let level = fireside_identity::security_level(&public_key, c);
                if level > best {
                    best = level;
                    shared.raise_identity(&public_key, c);
                }
            }
            counter = counter.saturating_add(SLICE);
            progress.tried.fetch_add(SLICE, Ordering::Relaxed);
            if reported.elapsed() >= IMPROVE_REPORT_INTERVAL {
                report_current();
                reported = Instant::now();
            }
            // Lets the page draw and handle input before the next slice.
            rt::sleep(Duration::ZERO).await;
        }
        *slot.lock().unwrap() = None;
        let level = {
            let identity = shared.identity.read().unwrap();
            if identity.public_key() != public_key {
                return; // The UI dropped this search's status when the identity changed.
            }
            shared.search_from_here(identity.uid(), counter);
            identity.security_level()
        };
        (shared.sink)(Event::Improve(ImproveEvent::Finished { level, reached: level >= target }));
    });
}
