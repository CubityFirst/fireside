//! Voice messages: recording one for a message box, listening to it before it's sent, and playing
//! those on messages. Drawing is in `ui/voice_messages.rs`, the sound in
//! [`fireside_core::voice_message`].
//!
//! A recording belongs to the message box it was started in, like the files waiting there, and is
//! sent from there or not at all. It stays in memory until it's sent, so nothing is left behind if
//! it isn't. Leaving the message box ends the recording and keeps it.
//!
//! The microphone has one use at a time. While it's recording you're muted in a call, on the
//! servers' side too, and so you are while listening to what you recorded: the microphone could hear
//! it.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use fireside_core::Command;
use fireside_core::files::{self, FileCommand, FileKey, OutgoingFile, Source};
use fireside_core::voice_message::{
    End, LEAST_BYTES, MAX_BYTES, MEDIA_TYPE, Progress, Recording as Recorded, VoiceMessage, bar, claimed_ms, file_name,
    whole_seconds,
};
use fireside_core::voice_messages::{RunId, VoiceMessageCommand, VoiceMessageEvent};
use rune::Tx;

use crate::attach::{Draft, Item, Spot};
use crate::slow_mode::now_ms;
use crate::state::{State, Status};

/// Bars of loudness shown while recording: the last few seconds.
pub const RECENT: usize = 48;
/// Reports in a row of nothing at all before saying so: about 2 seconds.
const SILENT: usize = 32;
/// What the engine reports for digital silence, in dBFS.
const SILENCE_DB: f32 = -100.0;
/// A recording that never gets louder than this has nothing to hear in it.
const NOTHING_DB: f32 = -65.0;
/// Most recordings waiting in message boxes.
const MAX_KEPT: usize = 10;
/// Most messages kept after they were played, for playing again.
const MAX_LOADED: usize = 12;

/// What the microphone is recording.
pub struct Recording {
    run: RunId,
    pub spot: Spot,
    pub ms: u32,
    /// How loud it was, oldest first.
    pub bars: VecDeque<u8>,
    silent: usize,
}

impl Recording {
    /// The microphone is open. Before that, nothing said is recorded.
    pub fn started(&self) -> bool {
        self.ms > 0
    }

    /// The microphone delivers digital silence.
    pub fn is_silent(&self) -> bool {
        self.silent >= SILENT
    }
}

/// A recording that waits to be sent.
pub struct Kept {
    pub file: OutgoingFile,
    pub message: Arc<VoiceMessage>,
    /// Why it ended, or why it wasn't sent.
    pub note: Option<String>,
}

/// Something that can be played.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// The recording waiting in a message box.
    Kept(Spot),
    /// On a message.
    Message(FileKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// It's on its way here.
    Loading,
    Playing,
    Paused,
}

/// What's playing, or paused. One at a time.
pub struct Playing {
    run: RunId,
    pub what: What,
    /// The message box on screen when it was started. It stops when that isn't any more.
    spot: Spot,
    pub ms: u32,
    pub stage: Stage,
    /// Its position is being dragged.
    seeking: bool,
}

impl Playing {
    pub fn run(&self) -> RunId {
        self.run
    }
}

/// A voice message that was fetched.
enum Loaded {
    Ready(Arc<VoiceMessage>),
    Failed(String),
}

/// You're still muted in a call after a recording.
struct Waiting {
    /// The server the call is on.
    call: u64,
    /// The message box that says so, or `None` if the server took that away: then it's said where
    /// the call is, in the sidebar.
    spot: Option<Spot>,
}

#[derive(Default)]
pub struct VoiceMessages {
    run: RunId,
    pub recording: Option<Recording>,
    /// Recordings that were asked to end and haven't come back yet, and what to say about why.
    ending: Vec<(RunId, Spot, Option<String>)>,
    kept: HashMap<Spot, Kept>,
    /// Why there's no recording, by message box.
    problems: HashMap<Spot, String>,
    /// A recording ended without being asked to, during a call. The call doesn't get the
    /// microphone back before you've noticed.
    waiting: Option<Waiting>,
    /// The microphone is being kept from calls, as the core and servers were last told.
    held: bool,
    pub playing: Option<Playing>,
    /// Last played last.
    loaded: Vec<(FileKey, Loaded)>,
}

impl VoiceMessages {
    pub fn kept(&self, spot: &Spot) -> Option<&Kept> {
        self.kept.get(spot)
    }

    pub fn problem(&self, spot: &Spot) -> Option<&str> {
        self.problems.get(spot).map(String::as_str)
    }

    /// The recording for this message box, if that's what the microphone is doing.
    pub fn recording_for(&self, spot: &Spot) -> Option<&Recording> {
        self.recording.as_ref().filter(|r| r.spot == *spot)
    }

    /// Whether you're muted in a call because of a recording.
    pub fn mutes(&self) -> bool {
        self.held
    }

    /// Whether the microphone stays out of the call until you say so in this message box, or in
    /// the sidebar for `None`.
    pub fn waits(&self, spot: Option<&Spot>) -> bool {
        self.waiting.as_ref().is_some_and(|w| w.spot.as_ref() == spot)
    }

    pub fn playing(&self, what: &What) -> Option<&Playing> {
        self.playing.as_ref().filter(|p| p.what == *what)
    }

    /// A message that has been fetched, or why it can't be played.
    pub fn loaded(&self, key: &FileKey) -> Option<Result<&Arc<VoiceMessage>, &str>> {
        self.loaded.iter().find(|(k, _)| k == key).map(|(_, loaded)| match loaded {
            Loaded::Ready(message) => Ok(message),
            Loaded::Failed(why) => Err(why.as_str()),
        })
    }

    /// Whether a fetch of this is for playing it.
    pub fn wants(&self, key: &FileKey) -> bool {
        self.playing.as_ref().is_some_and(|p| p.stage == Stage::Loading && p.what == What::Message(key.clone()))
    }

    fn message(&self, what: &What) -> Option<&Arc<VoiceMessage>> {
        match what {
            What::Kept(spot) => self.kept.get(spot).map(|kept| &kept.message),
            What::Message(key) => self.loaded(key)?.ok(),
        }
    }

    /// The message boxes with a recording, or a problem with one.
    pub(crate) fn spots(&self) -> impl Iterator<Item = &Spot> {
        let ending = self.ending.iter().map(|(_, spot, _)| spot);
        self.kept.keys().chain(self.problems.keys()).chain(ending).chain(self.recording.as_ref().map(|r| &r.spot))
    }

    pub fn recording_run(&self) -> Option<RunId> {
        self.recording.as_ref().map(|r| r.run)
    }

    fn next_run(&mut self) -> RunId {
        self.run += 1;
        self.run
    }

    fn keep_loaded(&mut self, key: FileKey, loaded: Loaded) {
        self.loaded.retain(|(k, _)| *k != key);
        self.loaded.push((key, loaded));
        if self.loaded.len() > MAX_LOADED {
            self.loaded.remove(0);
        }
    }
}

/// The length its sender gives a voice message, in ms, or `None` if a file isn't one as far as its
/// name, type and size say.
pub fn is_voice_message(item: &Item) -> Option<u32> {
    claimed_ms(&item.name).filter(|_| item.media_type == MEDIA_TYPE && item.source.size() <= MAX_BYTES)
}

/// `65000` as `1:05`.
pub fn clock(ms: u32) -> String {
    format!("{}:{:02}", ms / 60_000, ms / 1000 % 60)
}

/// How long something is, the same as in its name.
pub fn length(ms: u32) -> String {
    clock(whole_seconds(ms) * 1000)
}

impl State {
    fn voice_command(&self, command: VoiceMessageCommand) {
        self.command(Command::VoiceMessage(command));
    }

    /// The message box you can see.
    fn visible_spot(&self) -> Option<Spot> {
        if self.chat_visible() { self.spot_on_screen() } else { None }
    }

    /// Keeps the microphone from calls while it has to be, and gives it back after.
    fn sync_microphone(&mut self) {
        self.settle_microphone(false);
    }

    /// [`Self::sync_microphone`], and has the recording `finish`. In a call the microphone stays
    /// open all the way: a recording starts before you're muted, and ends after that's over.
    /// Nothing is sent meanwhile, as it's only let go of last.
    fn settle_microphone(&mut self, finish: bool) {
        let v = &self.voice_messages;
        let listening =
            v.playing.as_ref().is_some_and(|p| matches!(p.what, What::Kept(_)) && p.stage == Stage::Playing);
        let recording = v.recording.is_some();
        let hold = recording || v.waiting.is_some() || listening;
        let changed = hold != std::mem::replace(&mut self.voice_messages.held, hold);
        if changed {
            self.send_voice_state();
        }
        if finish {
            self.voice_command(VoiceMessageCommand::Finish);
        }
        if changed && !hold {
            self.voice_command(VoiceMessageCommand::Release);
        } else if changed && !recording {
            self.voice_command(VoiceMessageCommand::Hold);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Recording

    /// Why a voice message can't be recorded for a message box now, or how large it may get.
    pub fn voice_limit(&self, spot: &Spot) -> Result<u64, String> {
        let max = self.attach_limit(spot)?;
        if max < LEAST_BYTES {
            return Err("Files here can't be large enough for a voice message.".into());
        }
        let v = &self.voice_messages;
        if v.recording.is_some() {
            return Err("You're recording a voice message.".into());
        }
        if v.kept.contains_key(spot) || v.ending.iter().any(|(_, s, _)| s == spot) {
            return Err("Send or discard the voice message you recorded first.".into());
        }
        if v.kept.len() + v.ending.len() >= MAX_KEPT {
            return Err("Send or discard the voice messages you recorded in other chats first.".into());
        }
        Ok(max)
    }

    /// The microphone in the message box on screen.
    pub fn record_voice(&mut self) {
        let Some(spot) = self.visible_spot() else { return };
        self.voice_messages.problems.remove(&spot);
        let max_bytes = match self.voice_limit(&spot) {
            Ok(max) => max,
            Err(why) => {
                self.voice_messages.problems.insert(spot, why);
                return;
            }
        };
        self.stop_playing();
        let v = &mut self.voice_messages;
        v.waiting = None;
        let run = v.next_run();
        v.recording = Some(Recording { run, spot, ms: 0, bars: VecDeque::new(), silent: 0 });
        self.voice_command(VoiceMessageCommand::Record { run, max_bytes });
        self.sync_microphone();
    }

    /// Ends the recording and keeps it. `note` says why, if you didn't ask for it.
    pub fn stop_recording(&mut self, note: Option<String>) {
        let v = &mut self.voice_messages;
        let Some(Recording { run, spot, .. }) = v.recording.take() else { return };
        v.ending.push((run, spot, note));
        self.settle_microphone(true);
    }

    /// Drops what's being recorded, or was, for a message box.
    pub fn discard_voice(&mut self, spot: &Spot) {
        if self.voice_messages.playing(&What::Kept(spot.clone())).is_some() {
            self.stop_playing();
        }
        let v = &mut self.voice_messages;
        v.recording.take_if(|r| r.spot == *spot);
        v.ending.retain(|(_, s, _)| s != spot);
        v.waiting.take_if(|w| w.spot.as_ref() == Some(spot));
        v.kept.remove(spot);
        v.problems.remove(spot);
        self.sync_microphone();
    }

    pub fn dismiss_voice_problem(&mut self, spot: &Spot) {
        self.voice_messages.problems.remove(spot);
        // With it goes the only "Talk again" there is, if a call is still waiting for that.
        self.voice_messages.waiting.take_if(|w| w.spot.as_ref() == Some(spot));
        self.sync_microphone();
    }

    /// Gives the microphone back to the call after a recording that ended by itself.
    pub fn talk_again(&mut self) {
        self.voice_messages.waiting = None;
        self.sync_microphone();
    }

    /// The microphone couldn't be opened, or went away. True if it was being recorded.
    pub(crate) fn recording_failed(&mut self, why: &str) -> bool {
        let Some(recording) = &self.voice_messages.recording else { return false };
        let (spot, started) = (recording.spot.clone(), recording.started());
        let why = format!("Couldn't use your microphone: {}.", why.trim_end_matches('.'));
        self.wait_for_you(Some(spot.clone()));
        if started {
            self.stop_recording(Some(why));
        } else {
            // It never opened, so there's nothing to keep.
            self.voice_messages.recording = None;
            self.voice_messages.problems.insert(spot, why);
            self.voice_command(VoiceMessageCommand::Hold);
            self.sync_microphone();
        }
        true
    }

    /// You may still be talking to a recording that just ended.
    fn wait_for_you(&mut self, spot: Option<Spot>) {
        if let Some(call) = self.voice_server().map(|s| s.bookmark.id) {
            self.voice_messages.waiting = Some(Waiting { call, spot });
        }
    }

    /// The message box on screen, if you're recording there, or still muted after that.
    pub(crate) fn talking_to(&self) -> Option<Spot> {
        let v = &self.voice_messages;
        let spot = v.recording.as_ref().map(|r| &r.spot).or(v.waiting.as_ref().and_then(|w| w.spot.as_ref()))?;
        self.visible_spot().filter(|here| here == spot)
    }

    /// After a server's event, which may have taken away the message box you were
    /// [talking to](Self::talking_to): its channel is gone, or you're in another call with the chat
    /// beside it. You didn't leave it, so you may still be talking.
    pub(crate) fn chat_taken(&mut self, before: Option<Spot>) {
        if before.is_some() && self.visible_spot() != before {
            self.wait_for_you(None);
            self.stop_recording(None);
            self.sync_microphone();
        }
    }

    fn recorded(&mut self, recorded: Recorded) {
        let v = &mut self.voice_messages;
        let (spot, note) = if let Some(i) = v.ending.iter().position(|(run, ..)| *run == recorded.run) {
            let (_, spot, note) = v.ending.remove(i);
            (spot, note)
        } else if let Some(r) = v.recording.take_if(|r| r.run == recorded.run) {
            self.wait_for_you(Some(r.spot.clone()));
            // Nothing listens any more, so it needn't be open.
            self.voice_command(VoiceMessageCommand::Hold);
            (r.spot, Some("That's as long as a voice message can be here.".to_owned()))
        } else {
            // Discarded meanwhile.
            return;
        };
        let note = note.or_else(|| {
            (recorded.loudest_db() < NOTHING_DB)
                .then(|| "There's nothing to hear in it. Check that your microphone isn't muted.".to_owned())
        });
        let made = files::new_id().and_then(|id| {
            let serial = u32::from_le_bytes([id.0[0], id.0[1], id.0[2], id.0[3]]);
            let bytes = recorded.into_file(serial).ok_or("Nothing was recorded.")?;
            let message = VoiceMessage::parse(&bytes)?;
            let (name, media_type) = (file_name(message.ms()), MEDIA_TYPE.to_owned());
            // An id of its own: the other one is in the file.
            let file = OutgoingFile { id: files::new_id()?, name, media_type, bytes: bytes.into() };
            Ok(Kept { file, message: Arc::new(message), note: note.clone() })
        });
        let v = &mut self.voice_messages;
        match made {
            Ok(kept) => {
                v.kept.insert(spot, kept);
            }
            Err(why) => {
                v.problems.insert(spot, note.unwrap_or(why));
            }
        }
        self.sync_microphone();
    }

    /// Ends what goes on for a message box you can't see any more, or may not send files from.
    /// However it was left: this runs before every frame. True if that changed anything.
    pub fn voice_left(&mut self) -> bool {
        let v = &self.voice_messages;
        if v.recording.is_none() && v.playing.is_none() && v.waiting.is_none() {
            return false;
        }
        let here = self.visible_spot();
        // The call may come back by itself after its server was out of reach. Until then you're in
        // none, and in any other you start afresh.
        let over = |call: u64| match self.voice_server() {
            Some(server) => server.bookmark.id != call,
            None => self.servers.iter().find(|s| s.bookmark.id == call).is_none_or(|s| s.status == Status::Online),
        };
        let v = &self.voice_messages;
        let left = |spot: &Spot| here.as_ref() != Some(spot);
        let (recording, playing) = (v.recording.as_ref(), v.playing.as_ref());
        // While a server is out of reach you may be back before the recording is done.
        let refused = recording.is_some_and(|r| match &r.spot {
            Spot::Channel(server, _) => {
                let online = self.servers.iter().any(|s| s.bookmark.id == *server && s.status == Status::Online);
                online && self.attach_limit(&r.spot).is_err()
            }
            Spot::Dm(_) => false,
        });
        let stop = refused || recording.is_some_and(|r| left(&r.spot));
        let quiet = playing.is_some_and(|p| left(&p.spot));
        let release = v.waiting.as_ref().is_some_and(|w| over(w.call) || w.spot.as_ref().is_some_and(left));
        // You're still there, so you may still be talking.
        let still = recording.filter(|r| refused && !left(&r.spot)).map(|r| r.spot.clone());
        if stop {
            if still.is_some() {
                self.wait_for_you(still);
            }
            self.stop_recording(refused.then(|| "You can't send files here any more, so it stopped.".to_owned()));
        }
        if quiet {
            self.stop_playing();
        }
        if release {
            self.talk_again();
        }
        stop || quiet || release
    }

    // -----------------------------------------------------------------------------------------
    // Sending

    /// Sends the recording waiting in the message box on screen, as a message of its own. What's
    /// written there and the files waiting there stay.
    pub fn send_voice(&mut self, spot: &Spot) {
        if self.visible_spot().as_ref() != Some(spot) {
            return;
        }
        let Some(size) = self.voice_messages.kept.get(spot).map(|kept| kept.file.bytes.len() as u64) else { return };
        let mut refusal = match self.attach_limit(spot) {
            Ok(max) if size > max => Some(crate::attach::too_big("It", size, max)),
            Ok(_) => None,
            Err(why) => Some(why.to_owned()),
        };
        if matches!(spot, Spot::Channel(..)) && self.slow_mode_wait(now_ms()).is_some() {
            refusal = refusal.or_else(|| Some("You have to wait before you can post here again.".into()));
        }
        if self.voice_messages.playing(&What::Kept(spot.clone())).is_some() {
            self.stop_playing();
        }
        self.voice_messages.waiting = None;
        self.sync_microphone();
        if refusal.is_some() {
            if let Some(kept) = self.voice_messages.kept.get_mut(spot) {
                kept.note = refusal;
            }
            return;
        }
        let Some(kept) = self.voice_messages.kept.remove(spot) else { return };
        self.post_voice(spot, Draft { file: kept.file, preview: None });
    }

    /// Puts a voice message whose sending was stopped back where it was. False if there's another.
    pub(crate) fn keep_again(&mut self, spot: &Spot, file: &OutgoingFile) -> bool {
        let v = &mut self.voice_messages;
        if v.recording_for(spot).is_some() || v.kept.contains_key(spot) || v.ending.iter().any(|(_, s, _)| s == spot) {
            return false;
        }
        let Ok(message) = VoiceMessage::parse(&file.bytes) else { return false };
        v.kept.insert(spot.clone(), Kept { file: file.clone(), message: Arc::new(message), note: None });
        true
    }

    // -----------------------------------------------------------------------------------------
    // Playing

    /// The button on a voice message: plays it, or stops there for now. One that isn't here yet is
    /// fetched first.
    pub fn toggle_message(&mut self, source: &Source) {
        // It would hear it.
        if self.voice_messages.recording.is_some() {
            return;
        }
        let what = What::Message(source.key());
        if self.voice_messages.message(&what).is_some() {
            return self.toggle_play(what);
        }
        let loading = self.voice_messages.wants(&source.key());
        self.stop_playing();
        let (false, Some(spot)) = (loading, self.visible_spot()) else { return };
        let v = &mut self.voice_messages;
        // One that failed is tried again.
        v.loaded.retain(|(key, _)| *key != source.key());
        let run = v.next_run();
        v.playing = Some(Playing { run, what, spot, ms: 0, stage: Stage::Loading, seeking: false });
        self.command(Command::File(FileCommand::Fetch(source.clone())));
    }

    /// Plays something that's here, from where it was, or stops there for now.
    pub fn toggle_play(&mut self, what: What) {
        match self.voice_messages.playing(&what).map(|p| (p.stage, p.ms)) {
            Some((Stage::Playing, _)) => {
                if let Some(playing) = &mut self.voice_messages.playing {
                    playing.stage = Stage::Paused;
                }
                self.voice_command(VoiceMessageCommand::Stop);
                self.sync_microphone();
            }
            Some((_, ms)) => self.play_from(what, ms),
            None => self.play_from(what, 0),
        }
    }

    fn play_from(&mut self, what: What, from_ms: u32) {
        let Some(message) = self.voice_messages.message(&what).cloned() else { return };
        let Some(spot) = self.visible_spot() else { return };
        // A recording would hear it.
        if self.voice_messages.recording.is_some() {
            return;
        }
        if self.voice_messages.playing(&what).is_none() {
            self.stop_playing();
        }
        if let What::Kept(spot) = &what
            && let Some(kept) = self.voice_messages.kept.get_mut(spot)
        {
            kept.note = None;
        }
        let v = &mut self.voice_messages;
        v.waiting = None;
        let run = v.next_run();
        v.playing = Some(Playing { run, what, spot, ms: from_ms, stage: Stage::Playing, seeking: false });
        self.sync_microphone();
        self.voice_command(VoiceMessageCommand::Play { run, message, from_ms });
    }

    /// Moves to `ms` in something that's here. It goes on from there when `done`, if it was playing.
    pub fn seek(&mut self, what: &What, ms: u32, done: bool) {
        let Some(total) = self.voice_messages.message(what).map(|m| m.ms()) else { return };
        let Some(spot) = self.visible_spot() else { return };
        let ms = ms.min(total);
        if self.voice_messages.playing(what).is_none() {
            if self.voice_messages.recording.is_some() {
                return;
            }
            self.stop_playing();
            let run = self.voice_messages.next_run();
            let what = what.clone();
            self.voice_messages.playing = Some(Playing { run, what, spot, ms, stage: Stage::Paused, seeking: !done });
            return;
        }
        let Some(playing) = &mut self.voice_messages.playing else { return };
        (playing.ms, playing.seeking) = (ms, !done);
        if done && playing.stage == Stage::Playing {
            self.play_from(what.clone(), ms);
        }
    }

    /// Moves `seconds` on, or back.
    pub fn seek_by(&mut self, what: &What, seconds: i32) {
        let at = self.voice_messages.playing(what).map_or(0, |p| p.ms);
        self.seek(what, at.saturating_add_signed(seconds.saturating_mul(1000)), true);
    }

    pub fn stop_playing(&mut self) {
        let Some(playing) = self.voice_messages.playing.take() else { return };
        match (playing.stage, playing.what) {
            (Stage::Loading, What::Message(key)) => {
                if !self.wanted(&key) {
                    self.command(Command::File(FileCommand::CancelFetch(key)));
                }
            }
            (Stage::Playing, _) => self.voice_command(VoiceMessageCommand::Stop),
            _ => {}
        }
        self.sync_microphone();
    }

    /// The speakers couldn't be opened, or stopped. True if something was playing on them.
    pub(crate) fn playing_failed(&mut self, why: &str) -> bool {
        let Some(playing) = self.voice_messages.playing.as_ref().filter(|p| p.stage == Stage::Playing) else {
            return false;
        };
        let what = playing.what.clone();
        self.stop_playing();
        self.cant_play(what, format!("Couldn't use your speakers: {}", why.trim_end_matches('.')));
        true
    }

    fn cant_play(&mut self, what: What, why: String) {
        match what {
            What::Kept(spot) => {
                if let Some(kept) = self.voice_messages.kept.get_mut(&spot) {
                    kept.note = Some(format!("{why}."));
                }
            }
            What::Message(key) => self.voice_messages.keep_loaded(key, Loaded::Failed(why)),
        }
    }

    /// A file arrived that may have been fetched to be played.
    pub(crate) fn voice_fetched(&mut self, key: &FileKey, result: &Result<Arc<[u8]>, String>) {
        if !self.voice_messages.wants(key) {
            return;
        }
        let message = match result {
            Ok(bytes) => VoiceMessage::parse(bytes).map_err(|why| format!("Can't play it: {why}")),
            Err(why) => Err(format!("Couldn't load it: {why}")),
        };
        // It's not on its way any more, whether it plays now or not.
        self.voice_messages.playing = None;
        match message {
            Ok(message) => {
                self.voice_messages.keep_loaded(key.clone(), Loaded::Ready(Arc::new(message)));
                self.play_from(What::Message(key.clone()), 0);
            }
            Err(why) => self.voice_messages.keep_loaded(key.clone(), Loaded::Failed(why)),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Events, and what's gone

    pub fn apply_voice_message(&mut self, event: VoiceMessageEvent) {
        match event {
            VoiceMessageEvent::Recording(Progress { run, ms, db, raw_db }) => {
                let Some(r) = self.voice_messages.recording.as_mut().filter(|r| r.run == run) else { return };
                r.ms = ms;
                r.silent = if raw_db <= SILENCE_DB { r.silent + 1 } else { 0 };
                if r.bars.len() == RECENT {
                    r.bars.pop_front();
                }
                r.bars.push_back(bar(db));
                self.voice_left();
            }
            VoiceMessageEvent::Recorded(recorded) => self.recorded(recorded),
            VoiceMessageEvent::Playing { run, ms } => {
                let playing = self.voice_messages.playing.as_mut();
                if let Some(p) = playing.filter(|p| p.run == run && p.stage == Stage::Playing && !p.seeking) {
                    p.ms = ms;
                }
            }
            VoiceMessageEvent::Ended { run, end } => {
                let Some(ended) = self.voice_messages.playing.take_if(|p| p.run == run) else { return };
                self.sync_microphone();
                if end == End::Broken {
                    self.cant_play(ended.what, "Can't play it: it's damaged".into());
                }
            }
        }
    }

    /// Drops the voice messages of messages that are gone, or not loaded any more.
    pub(crate) fn forget_voice_files(&mut self, kept: impl Fn(&FileKey) -> bool) {
        self.voice_messages.loaded.retain(|(key, _)| kept(key));
        if matches!(self.voice_messages.playing.as_ref().map(|p| &p.what), Some(What::Message(key)) if !kept(key)) {
            self.stop_playing();
        }
    }

    /// Drops everything, for another identity.
    pub(crate) fn reset_voice_messages(&mut self) {
        let run = self.voice_messages.run;
        if matches!(self.voice_messages.playing.as_ref().map(|p| p.stage), Some(Stage::Playing)) {
            self.voice_command(VoiceMessageCommand::Stop);
        }
        // News of what was going on means nothing any more, as runs go on.
        let held = self.voice_messages.held;
        self.voice_messages = VoiceMessages { run, held, ..Default::default() };
        self.sync_microphone();
    }

    /// Pressing the microphone moves the keyboard on to stopping, and that to listening.
    pub fn record_pressed(&mut self, tx: &mut Tx) {
        self.record_voice();
        if self.voice_messages.recording.is_some() {
            tx.focus_when_shown(crate::ui::voice_messages::STOP, false);
        }
    }

    pub fn stop_pressed(&mut self, tx: &mut Tx) {
        self.stop_recording(None);
        // Not Send, which a second press would go to.
        tx.focus_when_shown(crate::ui::voice_messages::LISTEN, false);
    }
}

#[cfg(test)]
mod tests {
    mod call;

    use fireside_core::Event;
    use fireside_core::files::FileEvent;
    use fireside_proto::{Permissions, ServerMsg};
    use rune::{Env, Key, KeyEvent, Mods, Runtime, TextEdit};

    use super::*;
    use crate::attach::Stage as Sending;
    use crate::demo_voice_messages::{fetch, hear, made_up, made_up_file, play_until, record, source};

    const HERE: Spot = Spot::Channel(1, 1);

    /// What the core was told since the last time.
    type Told = Box<dyn FnMut() -> Vec<Command>>;

    fn listen(s: &mut State) -> Told {
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        Box::new(move || std::iter::from_fn(|| rx.try_recv().ok()).collect())
    }

    /// A chat, in a voice call or not.
    fn chat(in_call: bool) -> (State, Told) {
        let mut s = crate::offline_state();
        crate::ensure_image_cache(&mut s);
        crate::demo(&mut s);
        s.select_text_channel(1);
        if !in_call {
            s.servers[0].users.iter_mut().for_each(|u| u.voice_channel = None);
        }
        assert_eq!(s.voice_server().is_some(), in_call);
        let rx = listen(&mut s);
        (s, rx)
    }

    /// What the core was told that matters here, in words.
    fn told(rx: &mut Told) -> Vec<String> {
        let words = |command| match command {
            Command::SetVoiceState { self_mute, .. } => Some(if self_mute { "mute" } else { "unmute" }.to_owned()),
            Command::VoiceMessage(command) => Some(match command {
                VoiceMessageCommand::Record { .. } => "record".into(),
                VoiceMessageCommand::Finish => "finish".into(),
                VoiceMessageCommand::Hold => "hold".into(),
                VoiceMessageCommand::Release => "release".into(),
                VoiceMessageCommand::Play { from_ms, .. } => format!("play {from_ms}"),
                VoiceMessageCommand::Stop => "stop".into(),
            }),
            Command::File(FileCommand::Post { .. }) => Some("post".into()),
            Command::File(FileCommand::Dm { .. }) => Some("dm".into()),
            Command::File(FileCommand::Fetch(_)) => Some("fetch".into()),
            Command::File(FileCommand::CancelFetch(_)) => Some("cancel".into()),
            _ => None,
        };
        rx().into_iter().filter_map(words).collect()
    }

    fn recorded(s: &mut State, run: RunId, ms: u32) {
        s.apply(Event::VoiceMessage(VoiceMessageEvent::Recorded(made_up(run, ms))));
    }

    fn other_channel(s: &State) -> fireside_proto::ChannelId {
        let text = |c: &&fireside_proto::Channel| c.kind == fireside_proto::ChannelKind::Text && c.id != 1;
        s.servers[0].channels.iter().find(text).expect("a second text channel").id
    }

    #[test]
    fn nothing_leaves_before_send_and_then_it_goes_alone() {
        let (mut s, mut rx) = chat(true);
        s.draft = TextEdit::new("not finished");
        s.attach_files(HERE, vec![crate::files::Incoming::Bytes { name: "notes.txt".into(), bytes: vec![b'x'; 3] }]);
        s.record_voice();
        // It isn't the call's from then on, and then you're muted on the servers too.
        assert_eq!(told(&mut rx), ["record", "mute"]);
        hear(&mut s, 3_000, false);
        let run = s.voice_messages.run;
        s.stop_recording(None);
        // And back in the call last, once it's certain that it has ended.
        assert_eq!(told(&mut rx), ["unmute", "finish", "release"]);
        recorded(&mut s, run, 3_000);
        let kept = s.voice_messages.kept(&HERE).unwrap();
        assert_eq!((kept.file.name.as_str(), kept.note.as_deref()), ("Voice message 0m03s.ogg", None));
        s.toggle_play(What::Kept(HERE));
        assert_eq!(told(&mut rx), ["mute", "hold", "play 0"]);
        assert!(s.attach.outgoing.is_empty());

        s.send_voice(&HERE);
        assert_eq!(told(&mut rx), ["stop", "unmute", "release", "post"]);
        let [o] = &s.attach.outgoing[..] else { panic!("one message") };
        assert_eq!((o.files.len(), o.files[0].file.name.as_str(), o.body.as_str()), (1, "Voice message 0m03s.ogg", ""));
        assert_eq!((s.draft.text.as_str(), s.attach.drafts(&HERE).len()), ("not finished", 1));
        assert!(s.voice_messages.kept(&HERE).is_none());
        s.send_voice(&HERE);
        assert_eq!(s.attach.outgoing.len(), 1, "once");
    }

    #[test]
    fn a_discarded_one_doesnt_turn_up_again() {
        for before_stopping in [true, false] {
            let (mut s, mut rx) = chat(true);
            s.record_voice();
            hear(&mut s, 1_000, false);
            let run = s.voice_messages.run;
            if !before_stopping {
                s.stop_recording(None);
            }
            s.discard_voice(&HERE);
            assert_eq!(told(&mut rx).last().unwrap(), "release");
            recorded(&mut s, run, 1_000);
            assert!(s.voice_messages.spots().next().is_none());
            assert!(!s.voice_messages.mutes());
        }
    }

    /// However you leave, it ends there, is kept there and can't be sent anywhere else.
    #[test]
    fn a_recording_stays_with_its_message_box() {
        let leave: [fn(&mut State); 6] = [
            |s| s.select_text_channel(other_channel(s)),
            |s| s.select(1),
            |s| s.open_user_settings(crate::state::UserTab::Voice),
            |s| s.page = crate::state::Page::Dms,
            |s| s.open_call(),
            |s| s.open_add(),
        ];
        for (i, leave) in leave.into_iter().enumerate() {
            let (mut s, mut rx) = chat(true);
            s.record_voice();
            hear(&mut s, 2_000, false);
            let run = s.voice_messages.run;
            told(&mut rx);
            leave(&mut s);
            assert!(s.voice_left(), "way {i}");
            assert!(!s.voice_left(), "way {i}: once");
            let told = told(&mut rx);
            assert!(told.ends_with(&["unmute".into(), "finish".into(), "release".into()]), "way {i}: {told:?}");
            recorded(&mut s, run, 2_000);
            assert!(s.voice_messages.kept(&HERE).is_some(), "way {i}");
            s.send_voice(&HERE);
            assert!(s.attach.outgoing.is_empty(), "way {i}: it isn't on screen");
            if let Some(there) = s.visible_spot() {
                s.send_voice(&there);
                assert!(s.attach.outgoing.is_empty(), "way {i}");
            }
        }
    }

    #[test]
    fn leaving_ends_playing_and_waiting_too() {
        let (mut s, mut rx) = chat(true);
        record(&mut s, 2_000);
        s.toggle_play(What::Kept(HERE));
        assert!(!s.voice_left());
        told(&mut rx);
        s.select_text_channel(other_channel(&s));
        assert!(s.voice_left());
        assert_eq!(told(&mut rx), ["stop", "unmute", "release"]);
        assert!(s.voice_messages.playing.is_none());

        s.record_voice();
        let run = s.voice_messages.run;
        recorded(&mut s, run, 1_000);
        assert!(s.voice_messages.mutes());
        s.select_text_channel(1);
        assert!(s.voice_left() && !s.voice_messages.mutes());
    }

    /// You may not have noticed that it ended, so what you go on saying isn't for the call.
    #[test]
    fn one_that_ends_by_itself_leaves_you_muted_in_a_call() {
        for (in_call, lost) in [(true, false), (true, true), (false, false)] {
            let (mut s, mut rx) = chat(in_call);
            s.record_voice();
            hear(&mut s, 2_000, false);
            told(&mut rx);
            let run = s.voice_messages.run;
            if lost {
                s.apply(Event::MicError("microphone stopped: unplugged".into()));
                assert_eq!(s.error, None);
            }
            recorded(&mut s, run, 2_000);
            let note = s.voice_messages.kept(&HERE).unwrap().note.clone().unwrap();
            assert!(note.contains(if lost { "unplugged" } else { "as long as" }), "{note}");
            assert_eq!((s.voice_messages.mutes(), s.voice_messages.waits(Some(&HERE))), (in_call, in_call));
            if in_call {
                // Nor does it stay open for nothing.
                assert_eq!(told(&mut rx), [if lost { "finish" } else { "hold" }]);
                s.talk_again();
            }
            assert!(told(&mut rx).ends_with(&["unmute".into(), "release".into()]));
        }
    }

    #[test]
    fn no_microphone_says_so_and_keeps_nothing() {
        let (mut s, mut rx) = chat(true);
        s.record_voice();
        let run = s.voice_messages.run;
        s.apply(Event::MicError("no microphone found".into()));
        assert!(s.voice_messages.problem(&HERE).unwrap().contains("no microphone found"));
        assert!(s.voice_messages.kept(&HERE).is_none() && s.error.is_none());
        assert_eq!(told(&mut rx), ["record", "mute", "hold"]);
        recorded(&mut s, run, 0);
        assert!(s.voice_messages.problem(&HERE).unwrap().contains("no microphone found"));
        // Trying again clears it.
        s.record_voice();
        assert_eq!(s.voice_messages.problem(&HERE), None);
        // Outside a recording it's an ordinary error.
        s.discard_voice(&HERE);
        s.apply(Event::MicError("no microphone".into()));
        assert_eq!(s.error.as_deref(), Some("no microphone"));
    }

    #[test]
    fn silence_is_pointed_out() {
        let (mut s, _rx) = chat(false);
        s.record_voice();
        assert!(!s.voice_messages.recording_for(&HERE).unwrap().started());
        hear(&mut s, 60 * (SILENT as u32 - 1), true);
        assert!(!s.voice_messages.recording_for(&HERE).unwrap().is_silent());
        hear(&mut s, 60, true);
        assert!(s.voice_messages.recording_for(&HERE).unwrap().is_silent());
        hear(&mut s, 60, false);
        assert!(!s.voice_messages.recording_for(&HERE).unwrap().is_silent());
        assert_eq!(s.voice_messages.recording_for(&HERE).unwrap().bars.len(), SILENT + 1);
    }

    fn deny(s: &mut State) {
        let mut roles = crate::demo_roles();
        roles[0].permissions = Permissions::DEFAULT_EVERYONE.difference(Permissions::ATTACH_FILES);
        crate::set_roles(s, roles, &[crate::MEMBER]);
    }

    #[test]
    fn losing_permission_stops_it_and_keeps_it() {
        let (mut s, _rx) = chat(false);
        s.record_voice();
        hear(&mut s, 1_000, false);
        let run = s.voice_messages.run;
        deny(&mut s);
        assert!(s.voice_left() && s.voice_messages.recording.is_none());
        recorded(&mut s, run, 1_000);
        assert!(s.voice_messages.kept(&HERE).unwrap().note.as_ref().unwrap().contains("can't send files here"));
        s.send_voice(&HERE);
        assert!(s.attach.outgoing.is_empty());
        assert!(s.voice_messages.kept(&HERE).unwrap().note.as_ref().unwrap().contains("permission"));
        // Nor can another be started.
        s.discard_voice(&HERE);
        s.record_voice();
        assert!(s.voice_messages.recording.is_none());
        assert!(s.voice_messages.problem(&HERE).unwrap().contains("permission"));
    }

    #[test]
    fn being_offline_ends_nothing_but_sending_waits() {
        let (mut s, _rx) = chat(false);
        s.record_voice();
        hear(&mut s, 1_000, false);
        let run = s.voice_messages.run;
        s.servers[0].status = Status::Connecting;
        assert!(!s.voice_left() && s.voice_messages.recording.is_some());
        s.stop_recording(None);
        recorded(&mut s, run, 1_000);
        s.send_voice(&HERE);
        assert!(s.voice_messages.kept(&HERE).unwrap().note.as_ref().unwrap().contains("not connected"));
        s.servers[0].status = Status::Online;
        s.send_voice(&HERE);
        assert_eq!(s.attach.outgoing.len(), 1);
    }

    #[test]
    fn a_channel_or_identity_thats_gone_takes_its_recordings_along() {
        for (identity, kept) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut s, mut rx) = chat(true);
            if kept {
                record(&mut s, 1_000);
            } else {
                s.record_voice();
            }
            let run = s.voice_messages.run;
            told(&mut rx);
            if identity {
                s.apply(Event::IdentitySwitched);
            } else {
                let channels = s.servers[0].channels.iter().filter(|c| c.id != 1).cloned().collect();
                let event = fireside_core::ServerEvent::Message(ServerMsg::ChannelsUpdated(channels));
                s.apply(Event::Server { server: 1, event });
            }
            s.voice_left();
            // With the channel, the call waits for you: you didn't stop it.
            let waits = !identity && !kept;
            assert_eq!(told(&mut rx).contains(&"release".to_owned()), !kept && !waits, "{identity} {kept}");
            recorded(&mut s, run, 1_000);
            assert!(s.voice_messages.spots().next().is_none(), "{identity} {kept}");
            assert_eq!((s.voice_messages.mutes(), s.voice_messages.waits(None)), (waits, waits));
        }
    }

    #[test]
    fn one_that_isnt_sent_can_be_tried_again_or_taken_back() {
        let (mut s, _rx) = chat(false);
        record(&mut s, 2_000);
        let bytes = s.voice_messages.kept(&HERE).unwrap().file.bytes.clone();
        s.send_voice(&HERE);
        let job = s.attach.outgoing[0].job;
        s.apply(Event::File(FileEvent::Failed { job, why: "the server is full".into() }));
        assert!(matches!(s.attach.outgoing[0].stage, Sending::Failed(_)));
        s.retry_job(job);
        assert_eq!(s.attach.outgoing[0].files[0].file.bytes, bytes);
        // Stopped with nothing else there: back where it was, and not among the files.
        s.take_back_job(job);
        s.apply(Event::File(FileEvent::Stopped(job)));
        assert!(s.attach.outgoing.is_empty() && s.attach.drafts(&HERE).is_empty());
        assert_eq!(s.voice_messages.kept(&HERE).unwrap().file.bytes, bytes);
        // With another there, neither is lost.
        s.send_voice(&HERE);
        let job = s.attach.outgoing[0].job;
        record(&mut s, 1_000);
        s.take_back_job(job);
        s.apply(Event::File(FileEvent::Stopped(job)));
        assert!(matches!(&s.attach.outgoing[0].stage, Sending::Failed(why) if why.contains("another voice message")));
        assert_eq!(s.voice_messages.kept(&HERE).unwrap().file.name, "Voice message 0m01s.ogg");
    }

    #[test]
    fn one_is_played_at_a_time_and_only_fetched_when_pressed() {
        let (mut s, mut rx) = chat(false);
        let (a, b) = (source(1, 9_000), source(2, 9_000));
        s.toggle_message(&a);
        assert_eq!(told(&mut rx), ["fetch"]);
        assert!(s.voice_messages.wants(&a.key()));
        // Another before that's here: the first isn't wanted any more, even if it comes.
        s.toggle_message(&b);
        assert_eq!(told(&mut rx), ["cancel", "fetch"]);
        let arrives = |s: &mut State, of: &Source, bytes: Vec<u8>| {
            s.apply(Event::File(FileEvent::Fetched { key: of.key(), result: Ok(bytes.into()) }));
        };
        arrives(&mut s, &a, made_up_file(2_000));
        assert_eq!(told(&mut rx), [""; 0]);
        arrives(&mut s, &b, made_up_file(3_000));
        assert_eq!(told(&mut rx), ["play 0"]);
        play_until(&mut s, 1_200);
        s.toggle_message(&b);
        assert_eq!((told(&mut rx), s.voice_messages.playing.as_ref().unwrap().ms), (vec!["stop".to_owned()], 1_200));
        s.toggle_message(&b);
        assert_eq!(told(&mut rx), ["play 1200"]);
        fetch(&mut s, &a, Ok(made_up_file(2_000)));
        assert_eq!(told(&mut rx), ["stop", "fetch", "play 0"]);
        // Listening to someone doesn't mute you in a call, and neither does its end.
        let run = s.voice_messages.playing.as_ref().unwrap().run;
        let ended = |run| Event::VoiceMessage(VoiceMessageEvent::Ended { run, end: End::Finished });
        s.apply(ended(run - 1));
        assert!(s.voice_messages.playing.is_some(), "that was the one before");
        s.apply(ended(run));
        assert!(s.voice_messages.playing.is_none() && told(&mut rx).is_empty());
        // It's here now.
        s.toggle_message(&a);
        assert_eq!(told(&mut rx), ["play 0"]);
        // Recording stops it, and nothing plays meanwhile.
        s.record_voice();
        assert_eq!(told(&mut rx), ["stop", "record", "mute"]);
        s.toggle_message(&a);
        assert_eq!(told(&mut rx), [""; 0]);
    }

    #[test]
    fn seeking_waits_for_the_drag_to_end() {
        let (mut s, mut rx) = chat(false);
        let (a, what) = (source(1, 9_000), What::Message(source(1, 9_000).key()));
        s.seek(&what, 500, true);
        assert!(s.voice_messages.playing.is_none(), "it isn't here");
        fetch(&mut s, &a, Ok(made_up_file(4_000)));
        told(&mut rx);
        s.seek(&what, 1_000, false);
        play_until(&mut s, 60);
        assert_eq!(s.voice_messages.playing.as_ref().unwrap().ms, 1_000, "it stays under the pointer");
        assert!(told(&mut rx).is_empty());
        s.seek(&what, 3_000, true);
        assert_eq!(told(&mut rx), ["play 3000"]);
        s.seek_by(&what, 500);
        s.seek_by(&what, -1);
        let played = told(&mut rx);
        assert!(played[0].starts_with("play 39") || played[0] == "play 4000", "{played:?}");
        s.toggle_message(&a);
        told(&mut rx);
        s.seek(&what, 700, true);
        assert!(told(&mut rx).is_empty(), "paused, it stays paused");
        s.toggle_message(&a);
        assert_eq!(told(&mut rx), ["play 700"]);
    }

    #[test]
    fn what_cant_be_played_says_why_and_can_be_tried_again() {
        let (mut s, mut rx) = chat(false);
        let a = source(1, 9_000);
        let why = |s: &State| s.voice_messages.loaded(&a.key()).unwrap().unwrap_err().to_owned();
        fetch(&mut s, &a, Ok(b"RIFF, or anything else".to_vec()));
        assert!(why(&s).starts_with("Can't play it: "), "{}", why(&s));
        fetch(&mut s, &a, Err("it's gone".into()));
        assert_eq!(why(&s), "Couldn't load it: it's gone");
        fetch(&mut s, &a, Ok(made_up_file(1_000)));
        assert!(s.voice_messages.loaded(&a.key()).unwrap().is_ok());
        let run = s.voice_messages.playing.as_ref().unwrap().run;
        s.apply(Event::VoiceMessage(VoiceMessageEvent::Ended { run, end: End::Broken }));
        assert_eq!(why(&s), "Can't play it: it's damaged");
        fetch(&mut s, &a, Ok(made_up_file(1_000)));
        told(&mut rx);
        s.apply(Event::AudioError("no speakers found".into()));
        assert_eq!((why(&s).as_str(), s.error.as_ref()), ("Couldn't use your speakers: no speakers found", None));
        assert!(s.voice_messages.playing.is_none());
        s.apply(Event::AudioError("no speakers found".into()));
        assert!(s.error.is_some(), "with nothing playing it's about something else");
    }

    #[test]
    fn only_so_many_are_held_on_to() {
        let (mut s, _rx) = chat(false);
        for n in 0..MAX_LOADED as u8 + 5 {
            fetch(&mut s, &source(n, 9_000), Ok(made_up_file(200)));
        }
        assert_eq!(s.voice_messages.loaded.len(), MAX_LOADED);
    }

    #[test]
    fn only_what_looks_like_one_is_one() {
        let item = |name: &str, media_type: &str, size| Item {
            source: source(1, size),
            name: name.into(),
            media_type: media_type.into(),
        };
        assert_eq!(is_voice_message(&item("Voice message 1m05s.ogg", MEDIA_TYPE, 9_000)), Some(65_000));
        assert_eq!(is_voice_message(&item("Voice message 1m05s.ogg", "application/pdf", 9_000)), None);
        assert_eq!((length(17_993), length(200)), ("0:18".into(), "0:01".into()));
        assert_eq!(is_voice_message(&item("song.ogg", MEDIA_TYPE, 9_000)), None);
        assert_eq!(is_voice_message(&item("Voice message 0m05s.ogg", MEDIA_TYPE, MAX_BYTES as usize + 1)), None);
    }

    fn app(s: State) -> Runtime<State> {
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn draw(rt: &mut Runtime<State>, at: f64) {
        rt.invalidate();
        rt.frame(at);
        rt.frame(at + 0.01);
    }

    /// Recorded, listened to and sent without a mouse, and nothing sent by a key too many.
    #[test]
    fn it_works_with_the_keyboard() {
        let (s, _rx) = chat(false);
        let mut rt = app(s);
        let space = |rt: &mut Runtime<State>| {
            let key = KeyEvent { key: Key::Text(" ".into()), mods: Mods::default() };
            rt.key(key.clone());
            rt.key_up(key);
            rt.frame(0.0);
        };
        rt.click("voice/record");
        let run = rt.state.voice_messages.run;
        hear(&mut rt.state, 1_000, false);
        draw(&mut rt, 0.1);
        assert!(rt.find("voice/bar").is_some());
        space(&mut rt);
        assert!(rt.state.voice_messages.recording.is_none(), "the focus went to Stop");
        recorded(&mut rt.state, run, 1_000);
        draw(&mut rt, 0.2);
        space(&mut rt);
        assert!(rt.state.attach.outgoing.is_empty(), "and then to Play");
        assert_eq!(rt.state.voice_messages.playing.as_ref().map(|p| p.stage), Some(Stage::Playing));
        draw(&mut rt, 0.3);
        rt.click("voice/send");
        assert_eq!(rt.state.attach.outgoing.len(), 1);
        draw(&mut rt, 0.4);
        rt.paste("next");
        draw(&mut rt, 0.5);
        assert_eq!(rt.state.draft.text, "next", "and back to writing");
    }

    #[test]
    fn servers_that_take_no_files_dont_offer_it() {
        for old in [true, false] {
            let (mut s, _rx) = chat(false);
            if old {
                s.servers[0].protocol = fireside_proto::attachment::SINCE - 1;
            } else {
                s.servers[0].info.as_mut().unwrap().attachments = None;
            }
            s.record_voice();
            assert!(s.voice_messages.recording.is_none());
            assert!(app(s).find("voice/record").is_none());
        }
        assert!(app(chat(false).0).find("voice/record").is_some());
        // Too little room for a word.
        let (mut s, _rx) = chat(false);
        s.servers[0].info.as_mut().unwrap().attachments = Some(fireside_proto::AttachmentLimits { max_bytes: 9_000 });
        s.record_voice();
        assert!(s.voice_messages.recording.is_none());
    }

    #[test]
    fn a_conversation_has_its_own() {
        let mut s = crate::offline_state();
        crate::ensure_image_cache(&mut s);
        crate::dms(&mut s);
        let mut rx = listen(&mut s);
        let spot = s.dm_spot().unwrap();
        record(&mut s, 1_000);
        told(&mut rx);
        s.send_voice(&HERE);
        assert!(s.attach.outgoing.is_empty());
        s.send_voice(&spot);
        assert_eq!(told(&mut rx), ["dm"]);
        assert_eq!((&s.attach.outgoing[0].spot, s.attach.outgoing.len()), (&spot, 1));
    }
}
