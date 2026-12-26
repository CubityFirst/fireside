//! The running audio engine: a control thread that owns the cpal streams, plus the device
//! callbacks. Capture is resampled, gated and Opus-encoded right in the input callback, and
//! playback is decoded and mixed in the output callback: cpal runs both at raised priority
//! (time-critical on Windows, real-time on macOS), so voice keeps flowing on a busy machine.
//! Every [`Audio`] method returns immediately.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fireside_proto::{VoiceCodec, VoiceSettings};

use crate::capture::{Controls, Output, Processor, Record};
use crate::cues::{self, Cue};
use crate::device;
use crate::enhance::Enhancer;
use crate::microphone::Microphone;
use crate::mixer::Mixer;
use crate::stream_sound::StreamSounds;
use crate::strong::{Pace, Strong};
use crate::voice_message::{End, Player, QUIET_AFTER, Recorder, VoiceMessage};
use crate::{AudioDevice, AudioEvent, AudioSettings, LocalUser, NoiseSuppression, SAMPLE_RATE, Source, TransmitMode};

/// How long to wait before reopening a device that failed.
const RETRY: Duration = Duration::from_secs(3);
/// Whether to watch that open streams keep going. On Linux one just stops, without an error, when the
/// sound server restarts (as in an update). Elsewhere the system says so.
const WATCHED: bool = cfg!(target_os = "linux");
/// How often to look at them.
const LOOK: Duration = Duration::from_secs(1);
/// How long nothing may happen on one: more than a busy computer, or headphones that change how
/// they're connected, usually take.
const STALLED: Duration = Duration::from_secs(3);
/// Speakers opened just for a chime stay open this much longer than the chime, covering
/// device latency.
const CUE_TAIL: Duration = Duration::from_millis(400);
/// How long after strong noise suppression was switched off to see whether it has faded out.
const FADED: Duration = Duration::from_millis(100);
/// How often to say how far a voice message has played.
const PLAYING_EVERY: Duration = Duration::from_millis(100);

type EventSink = Arc<dyn Fn(AudioEvent) + Send + Sync>;
type PacketSink = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// [`Controls`] as atomics, so that most can change without the input callback's lock. What
/// decides whether sound may be sent only changes under it ([`Audio::controls`]).
#[derive(Default)]
struct AtomicControls {
    push_to_talk: AtomicBool,
    transmit: AtomicBool,
    monitor: AtomicBool,
    hear: AtomicBool,
    /// A [`Record`] as a number.
    record: AtomicU8,
    echo_cancellation: AtomicBool,
    /// A [`NoiseSuppression`], in the order it lists them.
    noise_suppression: AtomicU8,
    /// 0 voice activity, 1 push-to-talk.
    mode: AtomicU8,
    threshold_bits: AtomicU32,
    /// Codec in the high 32 bits (0 voice, 1 music), bitrate in the low 32.
    codec: AtomicU64,
    input_gain_bits: AtomicU32,
}

impl AtomicControls {
    fn new(settings: &AudioSettings) -> Self {
        let controls = Self::default();
        controls.set_mode(settings.mode, settings.vad_threshold_db);
        controls.set_codec(VoiceSettings::default());
        controls.set_cleanup(settings.echo_cancellation, settings.noise_suppression);
        controls.input_gain_bits.store(settings.input_volume.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
        controls
    }

    fn set_mode(&self, mode: TransmitMode, threshold_db: f32) {
        self.mode.store(matches!(mode, TransmitMode::PushToTalk) as u8, Ordering::Relaxed);
        self.threshold_bits.store(threshold_db.to_bits(), Ordering::Relaxed);
    }

    fn set_cleanup(&self, echo_cancellation: bool, noise_suppression: NoiseSuppression) {
        self.echo_cancellation.store(echo_cancellation, Ordering::Relaxed);
        self.noise_suppression.store(noise_suppression as u8, Ordering::Relaxed);
    }

    /// Strong noise suppression gave up. It stays off, whatever happens to the microphone, until
    /// it's asked for again. Returns false if it's off already: something else was asked for since.
    fn step_down(&self) -> bool {
        let (strong, standard) = (NoiseSuppression::Strong as u8, NoiseSuppression::Standard as u8);
        self.noise_suppression.compare_exchange(strong, standard, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    }

    fn wants_strong(&self) -> bool {
        self.noise_suppression.load(Ordering::Relaxed) == NoiseSuppression::Strong as u8
    }

    fn set_codec(&self, settings: VoiceSettings) {
        let codec = matches!(settings.codec, VoiceCodec::OpusMusic) as u64;
        self.codec.store(codec << 32 | settings.bitrate as u64, Ordering::Relaxed);
    }

    fn set_record(&self, record: Record) {
        self.record.store(record as u8, Ordering::Relaxed);
    }

    fn record(&self) -> Record {
        match self.record.load(Ordering::Relaxed) {
            0 => Record::Off,
            1 => Record::On,
            _ => Record::Held,
        }
    }

    fn wants_input(&self) -> bool {
        self.snapshot().wants_input()
    }

    /// Your own microphone is playing on the speakers.
    fn hearing(&self) -> bool {
        self.monitor.load(Ordering::Relaxed) && self.hear.load(Ordering::Relaxed)
    }

    fn snapshot(&self) -> Controls {
        let codec = self.codec.load(Ordering::Relaxed);
        Controls {
            mode: if self.mode.load(Ordering::Relaxed) == 1 {
                TransmitMode::PushToTalk
            } else {
                TransmitMode::VoiceActivity
            },
            threshold_db: f32::from_bits(self.threshold_bits.load(Ordering::Relaxed)),
            push_to_talk: self.push_to_talk.load(Ordering::Relaxed),
            transmit: self.transmit.load(Ordering::Relaxed),
            monitor: self.monitor.load(Ordering::Relaxed),
            hear: self.hear.load(Ordering::Relaxed),
            record: self.record(),
            echo_cancellation: self.echo_cancellation.load(Ordering::Relaxed),
            noise_suppression: match self.noise_suppression.load(Ordering::Relaxed) {
                0 => NoiseSuppression::Off,
                1 => NoiseSuppression::Standard,
                _ => NoiseSuppression::Strong,
            },
            codec: VoiceSettings {
                codec: if codec >> 32 == 1 { VoiceCodec::OpusMusic } else { VoiceCodec::OpusVoice },
                bitrate: codec as u32,
            },
            input_gain: f32::from_bits(self.input_gain_bits.load(Ordering::Relaxed)),
        }
    }
}

struct State {
    controls: AtomicControls,
    playback: AtomicBool,
    mixer: Arc<Mutex<Mixer>>,
    /// Lives across input streams so sequence numbers and bursts carry over a device switch. The
    /// input callback holds it while it runs; others only for a moment, to note a change in what
    /// may be sent, or around opening and closing a stream.
    microphone: Mutex<Microphone>,
    events: EventSink,
    outgoing: PacketSink,
}

impl State {
    fn new(settings: &AudioSettings, events: EventSink, outgoing: PacketSink) -> Self {
        let mixer = Mixer::with_volume(settings.output_volume);
        let processor = Processor::new(VoiceSettings::default(), settings.vad_threshold_db, &mixer);
        Self {
            controls: AtomicControls::new(settings),
            playback: AtomicBool::new(false),
            mixer: Arc::new(Mutex::new(mixer)),
            microphone: Mutex::new(Microphone::new(processor)),
            events,
            outgoing,
        }
    }

    /// Goes on with standard noise suppression, and says why.
    fn strong_stopped(&self, too_slow: bool) {
        if self.controls.step_down() {
            (self.events)(AudioEvent::StrongSuppressionStopped { too_slow });
        }
    }

    fn emit(&self, output: Output) {
        match output {
            Output::Datagram(datagram) => (self.outgoing)(datagram),
            Output::Speaking(on) => (self.events)(AudioEvent::LocalSpeaking(on)),
            Output::Level { db, raw_db } => (self.events)(AudioEvent::InputLevel { db, raw_db }),
            Output::StrongGaveUp { too_slow } => self.strong_stopped(too_slow),
            Output::Recording(progress) => (self.events)(AudioEvent::Recording(progress)),
            Output::Recorded(recording) => (self.events)(AudioEvent::Recorded(recording)),
        }
    }
}

enum Ctl {
    /// Something changed that decides which streams should be open, or what's taken out of the
    /// microphone.
    Reconcile,
    Devices {
        input: Option<AudioDevice>,
        output: Option<AudioDevice>,
    },
    ListDevices,
    /// Monitoring or recording started: say so again if the microphone can't be opened.
    Monitoring,
    /// Strong noise suppression is ready.
    StrongLoaded(Result<Box<Strong>, String>),
    /// A voice message starts: say so again if the speakers can't be opened.
    Playing,
    /// Keep the speakers open for a chime this long.
    Cue(Duration),
    StreamFailed {
        input: bool,
        /// Which stream, as in [`Slot::stream`].
        id: u64,
        error: String,
    },
}

/// Handle to the audio engine. Dropping it stops the engine and closes the devices.
///
/// Devices open lazily: the microphone only while transmitting is allowed, the level monitor is
/// on or a voice message is recorded, the speakers only while something plays. With no devices at all (CI, headless boxes)
/// everything still works; failures arrive as [`AudioEvent::Error`].
pub struct Audio {
    state: Arc<State>,
    ctl: Sender<Ctl>,
}

impl Audio {
    /// Starts the engine. `events` gets [`AudioEvent`]s; `outgoing` gets each voice datagram to
    /// send (already in the client-to-server layout). Both are called from audio threads,
    /// including the real-time device callbacks, and must return quickly without blocking.
    pub fn start(
        settings: AudioSettings,
        events: impl Fn(AudioEvent) + Send + Sync + 'static,
        outgoing: impl Fn(Vec<u8>) + Send + Sync + 'static,
    ) -> Self {
        let state = Arc::new(State::new(&settings, Arc::new(events), Arc::new(outgoing)));
        let (ctl_tx, ctl_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("fireside-audio".into())
            .spawn({
                let (state, ctl) = (state.clone(), ctl_tx.clone());
                // Built on its own thread: cpal streams can't move between threads on every
                // platform.
                move || Control::new(state, ctl, settings.input_device, settings.output_device).run(ctl_rx)
            })
            .expect("spawn audio thread");
        Self { state, ctl: ctl_tx }
    }

    /// Runs `f`, which may change what's sent, then asks the control thread to open or close the
    /// microphone if that changed whether it's needed.
    fn controls(&self, f: impl FnOnce(&AtomicControls)) {
        let state = &self.state;
        // Changed and noted under the callback's lock: it sees either all of it or nothing, and
        // changes made at the same time are noted in the order they take effect.
        let mut microphone = state.microphone.lock();
        let before = state.controls.wants_input();
        f(&state.controls);
        let after = state.controls.wants_input();
        // A poisoned lock means the callback panicked, so nothing is sent any more.
        if let Ok(microphone) = &mut microphone {
            microphone.changed(&state.controls.snapshot(), Instant::now(), &mut |output| state.emit(output));
        }
        drop(microphone);
        if after != before {
            let _ = self.ctl.send(Ctl::Reconcile);
        }
    }

    pub fn set_mode(&self, mode: TransmitMode, vad_threshold_db: f32) {
        self.controls(|c| c.set_mode(mode, vad_threshold_db));
    }

    /// Push-to-talk key pressed or released.
    pub fn set_push_to_talk(&self, pressed: bool) {
        self.controls(|c| c.push_to_talk.store(pressed, Ordering::Relaxed));
    }

    /// Whether the microphone may transmit at all (in a voice channel, not muted or deafened).
    /// Disallowing it ends a talk burst in progress before returning, so the end-of-burst
    /// datagram goes out ahead of anything the caller sends next (e.g. a mute the server would
    /// drop it for).
    pub fn set_transmit(&self, allowed: bool) {
        self.controls(|c| c.transmit.store(allowed, Ordering::Relaxed));
    }

    /// Whether anything may be sent now: it's allowed, and the microphone isn't being tested or
    /// recorded.
    pub fn may_send(&self) -> bool {
        self.state.controls.snapshot().may_send()
    }

    /// Reports [`AudioEvent::InputLevel`] while on, opening the microphone if needed. Nothing is
    /// sent meanwhile, whatever [`Self::set_transmit`] says.
    pub fn set_monitor(&self, on: bool) {
        if on {
            let _ = self.ctl.send(Ctl::Monitoring);
        }
        self.hearing(|c| c.monitor.store(on, Ordering::Relaxed));
    }

    /// Plays your own microphone on the speakers while monitoring is on, as others would hear
    /// it. Nothing is sent anywhere for it.
    pub fn set_hear(&self, on: bool) {
        self.hearing(|c| c.hear.store(on, Ordering::Relaxed));
    }

    /// Runs `f`, then opens or closes the speakers for hearing yourself if it changed that.
    fn hearing(&self, f: impl FnOnce(&AtomicControls)) {
        let before = self.state.controls.hearing();
        self.controls(f);
        if self.state.controls.hearing() != before {
            self.state.mixer.lock().unwrap().clear_heard();
            let _ = self.ctl.send(Ctl::Reconcile);
        }
    }

    /// Records a voice message from now on, of at most `max_bytes`, opening the microphone if
    /// needed: whatever it hears, without voice activity or push-to-talk. Nothing is sent
    /// meanwhile, whatever [`Self::set_transmit`] says. Reports [`AudioEvent::Recording`] with
    /// this `run`, and [`AudioEvent::Recorded`] when there's no room for more, still sending
    /// nothing.
    pub fn start_recording(&self, run: u64, max_bytes: u64) {
        let recorder = Recorder::new(run, max_bytes);
        let _ = self.ctl.send(Ctl::Monitoring);
        self.controls(|c| c.set_record(Record::Held));
        self.set_recorder(Some(recorder));
        self.controls(|c| c.set_record(Record::On));
    }

    /// Stops recording and answers with [`AudioEvent::Recorded`], unless it came already. Nothing
    /// is sent until [`Self::end_recording`].
    pub fn finish_recording(&self) {
        self.controls(|c| c.set_record(if c.record() == Record::Off { Record::Off } else { Record::Held }));
        if let Ok(mut microphone) = self.state.microphone.lock() {
            microphone.processor.finish_recording(&mut |output| self.state.emit(output));
        }
    }

    /// Sends nothing until [`Self::end_recording`]: a recording that hasn't been sent is playing.
    pub fn hold_microphone(&self) {
        self.controls(|c| c.set_record(Record::Held));
    }

    /// Drops what's being recorded, if anything is, and lets the microphone go to a call again.
    /// Nothing captured before this does, nor for a moment after.
    pub fn end_recording(&self) {
        if let Ok(mut microphone) = self.state.microphone.lock()
            && self.state.controls.record() != Record::Off
        {
            microphone.quiet_until(Instant::now() + QUIET_AFTER);
        }
        self.controls(|c| c.set_record(Record::Off));
        self.set_recorder(None);
    }

    fn set_recorder(&self, recorder: Option<Recorder>) {
        if let Ok(mut microphone) = self.state.microphone.lock() {
            microphone.processor.record(recorder);
        }
    }

    /// Plays a voice message from `from_ms` on, in place of any other, opening the speakers for
    /// it. Reports [`AudioEvent::MessagePlaying`] and [`AudioEvent::MessageEnded`] with this `run`.
    pub fn play_message(&self, run: u64, message: Arc<VoiceMessage>, from_ms: u32) {
        self.set_message(Some(Player::new(run, message, from_ms)));
        let _ = self.ctl.send(Ctl::Playing);
    }

    pub fn stop_message(&self) {
        self.set_message(None);
        let _ = self.ctl.send(Ctl::Reconcile);
    }

    fn set_message(&self, player: Option<Player>) {
        let old = self.state.mixer.lock().unwrap().set_message(player);
        drop(old);
    }

    /// Takes what the speakers play, and background noise, out of the microphone. Fades in or
    /// out over the next few frames. [`NoiseSuppression::Strong`] takes a second or two to get
    /// ready the first time, on standard meanwhile. If it had to give up
    /// ([`AudioEvent::StrongSuppressionStopped`]), asking for it again tries again.
    pub fn set_cleanup(&self, echo_cancellation: bool, noise_suppression: NoiseSuppression) {
        self.state.controls.set_cleanup(echo_cancellation, noise_suppression);
        let _ = self.ctl.send(Ctl::Reconcile);
    }

    /// Whether received voice is played (in a voice channel and not deafened).
    pub fn set_playback(&self, on: bool) {
        if self.state.playback.swap(on, Ordering::Relaxed) != on {
            let mut mixer = self.state.mixer.lock().unwrap();
            mixer.play_stream_sounds(on);
            if !on {
                mixer.clear_audio();
            }
            drop(mixer);
            let _ = self.ctl.send(Ctl::Reconcile);
        }
    }

    /// Codec settings of the channel being transmitted to. Applied from the next frame.
    pub fn set_codec(&self, settings: VoiceSettings) {
        self.state.controls.set_codec(settings);
    }

    /// Microphone and speaker volume as linear gains, 0.0 to 2.0. Applied from the next frame.
    pub fn set_volumes(&self, input: f32, output: f32) {
        self.state.controls.input_gain_bits.store(input.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
        self.state.mixer.lock().unwrap().set_volume(output);
    }

    /// Devices from [`AudioEvent::Devices`], or `None` for the default: the system default
    /// microphone, and the default communications device for output where the system has one
    /// (Windows), else the system default.
    pub fn set_devices(&self, input: Option<AudioDevice>, output: Option<AudioDevice>) {
        let _ = self.ctl.send(Ctl::Devices { input, output });
    }

    /// Plays a chime, opening the speakers for it if voice playback is off (e.g. just after
    /// leaving).
    pub fn play_cue(&self, cue: Cue) {
        let samples = cues::samples(cue);
        let length = Duration::from_secs_f32(samples.len() as f32 / SAMPLE_RATE as f32);
        self.state.mixer.lock().unwrap().play_cue(&samples);
        let _ = self.ctl.send(Ctl::Cue(length));
    }

    /// Plays a soundboard sound (48 kHz interleaved stereo, see [`crate::sound::decode`]) at the
    /// local volume of whoever played it (`None` for yourself), opening the speakers for it like
    /// [`Self::play_cue`]. False if they're muted here, so nothing plays.
    pub fn play_sound(&self, stereo: &[f32], from: Option<Source>) -> bool {
        let length = Duration::from_secs_f32(stereo.len() as f32 / (2 * SAMPLE_RATE) as f32);
        let audible = self.state.mixer.lock().unwrap().play_sound(stereo, from);
        if audible {
            let _ = self.ctl.send(Ctl::Cue(length));
        }
        audible
    }

    /// Answers with [`AudioEvent::Devices`] (enumerating can be slow, so it's asynchronous).
    pub fn list_devices(&self) {
        let _ = self.ctl.send(Ctl::ListDevices);
    }

    /// Local mute and volume (0.0 to 2.0) for one person, by UID.
    pub fn set_local_user(&self, uid: String, user: LocalUser) {
        self.state.mixer.lock().unwrap().set_user(uid, user);
    }

    /// Records who a sender is, so their per-UID settings apply.
    pub fn set_source_uid(&self, source: Source, uid: String) {
        self.state.mixer.lock().unwrap().set_uid(source, uid);
    }

    /// Where to play the sounds of screen shares. They follow [`Self::set_playback`].
    pub fn stream_sounds(&self) -> StreamSounds {
        self.state.mixer.lock().unwrap().stream_sounds()
    }

    /// Forgets a sender who left.
    pub fn remove_source(&self, source: Source) {
        self.state.mixer.lock().unwrap().remove(source);
    }

    /// Forgets every sender on a server whose connection ended.
    pub fn remove_server(&self, server: u64) {
        self.state.mixer.lock().unwrap().remove_server(server);
    }

    /// Queues a received voice frame for playback. Dropped while playback is off.
    pub fn push(&self, source: Source, seq: u16, opus: &[u8]) {
        if self.state.playback.load(Ordering::Relaxed) {
            self.state.mixer.lock().unwrap().push(source, seq, opus);
        }
    }
}

/// One direction's stream and its failure bookkeeping.
#[derive(Default)]
struct Slot {
    /// With its number, from [`Control::streams`].
    stream: Option<(u64, device::Open)>,
    /// How often its callback had run when last looked at, and when that last changed.
    calls: Option<(u32, Instant)>,
    /// Don't try to open before this.
    retry_at: Option<Instant>,
    /// An error was reported and nothing has worked since; stay quiet.
    reported: bool,
}

impl Slot {
    /// Drops the stream. Returns whether one was open.
    fn close(&mut self) -> bool {
        self.retry_at = None;
        self.stream.take().is_some()
    }

    fn failed(&mut self, input: bool, error: String, events: &EventSink) {
        self.stream = None;
        self.retry_at = Some(Instant::now() + RETRY);
        if !self.reported {
            self.reported = true;
            tracing::warn!("audio: {error}");
            events(if input { AudioEvent::MicError(error) } else { AudioEvent::Error(error) });
        } else {
            tracing::debug!("audio: {error}");
        }
    }

    fn opened(&mut self, id: u64, stream: device::Open) {
        self.stream = Some((id, stream));
        self.calls = Some((0, Instant::now()));
        self.retry_at = None;
        // One that's watched has to do something first.
        self.reported &= WATCHED;
    }

    /// Whether the open stream has stopped without a word, as of `now`, and if so whether it ever
    /// did anything.
    fn stalled(&mut self, now: Instant) -> Option<bool> {
        let (_, stream) = self.stream.as_ref()?;
        let (seen, since) = self.calls.as_mut()?;
        let calls = stream.calls();
        if calls != *seen {
            (*seen, *since) = (calls, now);
            self.reported = false;
            return None;
        }
        (now.saturating_duration_since(*since) >= STALLED).then_some(calls != 0)
    }

    fn due(&self) -> bool {
        self.stream.is_none() && self.retry_at.is_none_or(|at| Instant::now() >= at)
    }
}

/// What has become of the model for strong noise suppression.
enum Loaded {
    No,
    /// A thread is at it.
    Loading,
    /// This one never hears anything: each microphone stream gets a copy, so that it's there from
    /// the start however often you mute.
    Yes(Box<Strong>),
}

struct Control {
    state: Arc<State>,
    ctl: Sender<Ctl>,
    input_device: Option<AudioDevice>,
    output_device: Option<AudioDevice>,
    input: Slot,
    output: Slot,
    /// How many streams there have been, which numbers them.
    streams: u64,
    /// Keep the speakers open until then for a chime.
    cue_until: Option<Instant>,
    /// How many channels are taken from the open microphone, 1 or 2.
    channels: Option<usize>,
    strong: Loaded,
    /// How the computer has kept up with it. Streams come and go with every mute, and one
    /// that's too slow would never be found out if each started over.
    pace: Pace,
    /// When to see again whether the microphone is done with strong noise suppression.
    faded_at: Option<Instant>,
    /// The voice message being played and how far it was, as last reported.
    message: Option<(u64, u32)>,
}

impl Control {
    fn new(state: Arc<State>, ctl: Sender<Ctl>, input: Option<AudioDevice>, output: Option<AudioDevice>) -> Self {
        Self {
            state,
            ctl,
            input_device: input,
            output_device: output,
            input: Slot::default(),
            output: Slot::default(),
            streams: 0,
            cue_until: None,
            channels: None,
            strong: Loaded::No,
            pace: Pace::default(),
            faded_at: None,
            message: None,
        }
    }

    fn run(mut self, rx: Receiver<Ctl>) {
        // Loaded as soon as it's wanted, so that the first microphone has it from the start too.
        self.reconcile_strong();
        loop {
            let playing = self.message.map(|_| Instant::now() + PLAYING_EVERY);
            let open = self.input.stream.is_some() || self.output.stream.is_some();
            let look = (WATCHED && open).then(|| Instant::now() + LOOK);
            let wait = [self.input.retry_at, self.output.retry_at, self.cue_until, self.faded_at, playing, look]
                .into_iter()
                .flatten()
                .min()
                .map_or(Duration::from_secs(60), |at| at.saturating_duration_since(Instant::now()));
            match rx.recv_timeout(wait) {
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.report_message();
            if WATCHED {
                self.close_stalled(Instant::now());
            }
            self.reconcile();
            self.reconcile_strong();
        }
        self.close_input();
    }

    /// Closes streams that stopped without a word, to be opened again: at once if it worked before,
    /// else like one that can't be opened.
    fn close_stalled(&mut self, now: Instant) {
        for input in [true, false] {
            let kind = if input { "microphone" } else { "speakers" };
            let slot = if input { &mut self.input } else { &mut self.output };
            match slot.stalled(now) {
                None => continue,
                Some(true) => {
                    tracing::warn!("audio: the {kind} stopped without an error, opening again");
                    slot.close();
                }
                Some(false) => {
                    slot.failed(input, format!("the {kind} opened, but nothing happens on it"), &self.state.events);
                }
            }
            if input {
                self.stop_processor();
            }
        }
    }

    /// Says how far the voice message being played is, or that it ended.
    fn report_message(&mut self) {
        let status = self.state.mixer.lock().unwrap().message();
        let Some((run, ms, end)) = status else {
            self.message = None;
            return;
        };
        if self.message != Some((run, ms)) {
            self.message = Some((run, ms));
            (self.state.events)(AudioEvent::MessagePlaying { run, ms });
        }
        let Some(end) = end else { return };
        self.message = None;
        let mut mixer = self.state.mixer.lock().unwrap();
        // Unless another has just taken its place.
        let ended = if mixer.message().is_some_and(|(now, ..)| now == run) { mixer.set_message(None) } else { None };
        drop(mixer);
        if ended.is_some() {
            if end == End::Finished {
                self.keep_speakers(Duration::ZERO);
            }
            (self.state.events)(AudioEvent::MessageEnded { run, end });
        }
    }

    /// Keeps the speakers open for something this long, and until it's been heard.
    fn keep_speakers(&mut self, length: Duration) {
        let until = Instant::now() + length + CUE_TAIL;
        self.cue_until = Some(self.cue_until.map_or(until, |at| at.max(until)));
    }

    fn handle(&mut self, msg: Ctl) {
        match msg {
            Ctl::Reconcile => {}
            Ctl::StrongLoaded(strong) => self.strong_loaded(strong),
            Ctl::Monitoring => {
                self.input.reported = false;
                self.input.retry_at = None;
            }
            Ctl::Playing => {
                self.output.reported = false;
                self.output.retry_at = None;
            }
            Ctl::Cue(length) => self.keep_speakers(length),
            Ctl::Devices { input, output } => {
                if input != self.input_device {
                    self.input_device = input;
                    self.close_input();
                    self.input = Slot::default();
                }
                if output != self.output_device {
                    self.output_device = output;
                    self.output = Slot::default();
                }
            }
            Ctl::ListDevices => {
                let (inputs, outputs) = device::list_devices();
                (self.state.events)(AudioEvent::Devices { inputs, outputs });
            }
            Ctl::StreamFailed { input, id, error } => {
                let slot = if input { &mut self.input } else { &mut self.output };
                // Only if it's still the stream that failed, not one reopened since.
                if slot.stream.as_ref().is_some_and(|(open, _)| *open == id) {
                    slot.failed(input, error, &self.state.events);
                    if input {
                        self.stop_processor();
                    }
                }
            }
        }
    }

    fn close_input(&mut self) {
        if self.input.close() {
            self.stop_processor();
        }
    }

    /// Ends any talk burst once the microphone is closed (its callback no longer runs).
    fn stop_processor(&mut self) {
        let state = &self.state;
        if let Ok(mut microphone) = state.microphone.lock() {
            microphone.processor.stop(&mut |output| state.emit(output));
        }
        self.channels = None;
        self.free_strong();
    }

    /// Frees the microphone's strong noise suppression once it's done with it. Not under its
    /// lock, which the callback would have to wait for. Returns whether it still has one, and
    /// whether that gave up.
    fn free_strong(&mut self) -> (bool, bool) {
        let Ok(mut microphone) = self.state.microphone.lock() else { return (false, false) };
        let idle = microphone.processor.take_idle_strong();
        let state = microphone.processor.strong_state();
        drop(microphone);
        if let Some(idle) = idle {
            self.pace = idle.pace();
        }
        state
    }

    /// Loads strong noise suppression, hands it to the microphone or frees it, to match what's
    /// wanted.
    fn reconcile_strong(&mut self) {
        let wanted = self.state.controls.wants_strong();
        let (in_use, gave_up) = self.free_strong();
        if !wanted {
            self.pace = Pace::default();
            if !matches!(self.strong, Loaded::Loading) {
                self.strong = Loaded::No;
            }
        }
        // Still to fade out, even if it's asked for again already: that takes another.
        self.faded_at = (in_use && (!wanted || gave_up)).then(|| Instant::now() + FADED);
        if !wanted || in_use {
            return;
        }
        match (&self.strong, self.channels) {
            (Loaded::No, _) => {
                self.strong = Loaded::Loading;
                let ctl = self.ctl.clone();
                let load = move || {
                    let strong = std::panic::catch_unwind(|| Strong::load(1));
                    let strong = strong.unwrap_or_else(|_| Err("loading it panicked".into()));
                    let _ = ctl.send(Ctl::StrongLoaded(strong));
                };
                // It takes too long to do here, where devices are opened and closed.
                if let Err(e) = std::thread::Builder::new().name("fireside-strong".into()).spawn(load) {
                    self.strong_loaded(Err(e.to_string()));
                }
            }
            // It was loaded, or asked for, with the microphone open.
            (Loaded::Yes(strong), Some(channels)) => {
                let strong = strong.for_stream(channels, self.pace.clone());
                // What comes back is dropped after the lock.
                let _unneeded = match self.state.microphone.lock() {
                    Ok(mut microphone) => microphone.processor.set_strong(strong),
                    Err(_) => None,
                };
            }
            _ => {}
        }
    }

    fn strong_loaded(&mut self, strong: Result<Box<Strong>, String>) {
        self.strong = match strong {
            Ok(strong) => Loaded::Yes(strong),
            Err(e) => {
                tracing::warn!("audio: no strong noise suppression, staying on standard: {e}");
                // Not tried again until it's asked for again.
                self.state.strong_stopped(false);
                Loaded::No
            }
        };
    }

    /// What cleans up a stream about to start. Made here even if it's switched off, so that
    /// switching it on mid-call costs the callback nothing.
    fn enhancer(&self, channels: usize) -> Enhancer {
        let played = self.state.mixer.lock().unwrap().played();
        let mut enhancer = Enhancer::new(channels, played);
        if let Loaded::Yes(strong) = &self.strong
            && self.state.controls.wants_strong()
        {
            let _none = enhancer.set_strong(strong.for_stream(channels, self.pace.clone()));
        }
        enhancer
    }

    /// Opens or closes streams to match what's wanted.
    fn reconcile(&mut self) {
        if !self.state.controls.wants_input() {
            self.close_input();
        } else if self.input.due() {
            self.streams += 1;
            let id = self.streams;
            let (state, ctl, gone) = (self.state.clone(), self.ctl.clone(), self.ctl.clone());
            let mut opening = None;
            let prepare = |channels| {
                opening = Some(channels);
                let enhancer = self.enhancer(channels);
                if let Ok(mut microphone) = self.state.microphone.lock() {
                    microphone.processor.set_enhancer(enhancer);
                }
            };
            let opened = device::open_input(
                self.input_device.as_ref(),
                prepare,
                move |captured, format, samples| {
                    if let Ok(mut microphone) = state.microphone.lock() {
                        // Read under the lock, so nothing is sent once `set_transmit` has ended
                        // the burst.
                        let controls = state.controls.snapshot();
                        microphone.captured(captured, format, samples, &controls, &mut |output| {
                            let gave_up = matches!(output, Output::StrongGaveUp { .. });
                            state.emit(output);
                            if gave_up {
                                let _ = gone.send(Ctl::Reconcile);
                            }
                        });
                    }
                },
                move |e| report(&ctl, true, id, e),
            );
            match opened {
                Ok((stream, name)) => {
                    tracing::info!("audio input: {name}");
                    self.input.opened(id, stream);
                    self.channels = opening;
                }
                Err(e) => {
                    self.input.failed(true, e, &self.state.events);
                    // Whatever was prepared for it.
                    self.stop_processor();
                }
            }
        }

        if self.cue_until.is_some_and(|at| Instant::now() >= at) {
            self.cue_until = None;
        }
        let wanted =
            self.state.playback.load(Ordering::Relaxed) || self.state.controls.hearing() || self.message.is_some();
        if !wanted && self.cue_until.is_none() {
            self.output.close();
            // Unplayed chimes are stale by the time the speakers open again.
            self.state.mixer.lock().unwrap().clear_cues();
        } else if self.output.due() {
            self.streams += 1;
            let id = self.streams;
            let ctl = self.ctl.clone();
            match device::open_output(self.output_device.as_ref(), self.state.mixer.clone(), move |e| {
                report(&ctl, false, id, e)
            }) {
                Ok((stream, name)) => {
                    tracing::info!("audio output: {name}");
                    self.output.opened(id, stream);
                }
                Err(e) => self.output.failed(false, e, &self.state.events),
            }
        }
    }
}

fn report(ctl: &Sender<Ctl>, input: bool, id: u64, error: cpal::Error) {
    if device::is_recoverable(error.kind()) {
        tracing::debug!("audio stream: {error}");
        return;
    }
    let kind = if input { "microphone" } else { "speakers" };
    let _ = ctl.send(Ctl::StreamFailed { input, id, error: format!("{kind} stopped: {error}") });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_round_trip_through_atomics() {
        let settings = AudioSettings {
            mode: TransmitMode::PushToTalk,
            vad_threshold_db: -37.5,
            noise_suppression: NoiseSuppression::Off,
            ..Default::default()
        };
        let c = AtomicControls::new(&settings);
        let music = VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 128_000 };
        c.set_codec(music);
        c.transmit.store(true, Ordering::Relaxed);
        let snap = c.snapshot();
        assert_eq!(snap.mode, TransmitMode::PushToTalk);
        assert_eq!(snap.threshold_db, -37.5);
        assert_eq!(snap.codec, music);
        assert!(snap.transmit && !snap.monitor && !snap.push_to_talk);
        assert!(snap.echo_cancellation && snap.noise_suppression == NoiseSuppression::Off);
        for level in [NoiseSuppression::Strong, NoiseSuppression::Standard, NoiseSuppression::Off] {
            c.set_cleanup(false, level);
            assert_eq!((c.snapshot().echo_cancellation, c.snapshot().noise_suppression), (false, level));
        }
        assert!(c.wants_input());
        // Hearing yourself is part of monitoring.
        c.hear.store(true, Ordering::Relaxed);
        assert!(!c.hearing());
        c.monitor.store(true, Ordering::Relaxed);
        assert!(c.hearing());
    }

    fn testable() -> (Audio, Arc<Mutex<Vec<Vec<u8>>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let settings = AudioSettings {
            // Nothing real is opened.
            input_device: Some("no such microphone".into()),
            output_device: Some("no such speakers".into()),
            vad_threshold_db: -60.0,
            echo_cancellation: false,
            noise_suppression: NoiseSuppression::Off,
            ..Default::default()
        };
        let mut audio = Audio::start(settings, |_| {}, {
            let sent = sent.clone();
            move |datagram| sent.lock().unwrap().push(datagram)
        });
        // The control thread hears nothing. Failing to open that microphone would end the burst, at a
        // moment that depends on how busy the computer is.
        audio.ctl = mpsc::channel().0;
        (audio, sent)
    }

    /// 20 ms of a tone captured `age` ago, handed over like the device's callback does.
    fn hand_over(audio: &Audio, age: Duration) {
        let tone: Vec<f32> = (0..960).map(|i| 0.3 * (i as f32 * 0.06).sin()).collect();
        let state = &audio.state;
        let captured = (Instant::now(), age);
        let mut microphone = state.microphone.lock().unwrap();
        let controls = state.controls.snapshot();
        microphone.captured(captured, (48_000, 1), &tone, &controls, &mut |output| state.emit(output));
    }

    /// Packets with sound in them.
    fn packets(sent: &Mutex<Vec<Vec<u8>>>) -> usize {
        let sent = std::mem::take(&mut *sent.lock().unwrap());
        sent.iter()
            .filter(|d| fireside_proto::voice::decode_outgoing(d).is_some_and(|(_, opus)| !opus.is_empty()))
            .count()
    }

    #[test]
    fn a_test_sends_nothing_whatever_else_says() {
        let (audio, sent) = testable();
        audio.set_transmit(true);
        (0..5).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert_eq!(packets(&sent), 5);
        audio.set_monitor(true);
        assert_eq!(sent.lock().unwrap().len(), 1, "the burst is ended before anything else happens");
        sent.lock().unwrap().clear();
        // Something allows it again, in the middle of the test.
        audio.set_transmit(false);
        audio.set_transmit(true);
        assert!(!audio.may_send());
        (0..10).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert_eq!(packets(&sent), 0);
        // Sound from the test, handed over after it: still not.
        audio.set_monitor(false);
        assert!(audio.may_send());
        hand_over(&audio, Duration::from_secs(1));
        assert_eq!(packets(&sent), 0);
        (0..3).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert_eq!(packets(&sent), 4, "with one of silence first");
    }

    /// Recording in a call: nothing of it is sent, and the call goes on afterwards.
    #[test]
    fn a_recording_never_reaches_a_call() {
        let (audio, sent) = testable();
        let recorded = |audio: &Audio| {
            let mut got = None;
            audio.state.microphone.lock().unwrap().processor.finish_recording(&mut |output| {
                if let Output::Recorded(recording) = output {
                    got = Some(recording.ms());
                }
            });
            got
        };
        audio.set_transmit(true);
        (0..5).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert_eq!(packets(&sent), 5);
        audio.start_recording(1, u64::MAX);
        assert_eq!(sent.lock().unwrap().len(), 1, "the burst is ended before anything else happens");
        sent.lock().unwrap().clear();
        // Said to the call, and handed over late.
        hand_over(&audio, Duration::from_secs(1));
        // Everything that could let it through, while recording.
        audio.set_transmit(false);
        audio.set_transmit(true);
        audio.set_mode(TransmitMode::PushToTalk, -60.0);
        audio.set_push_to_talk(true);
        assert!(!audio.may_send());
        (0..10).for_each(|_| hand_over(&audio, Duration::ZERO));
        // Asked to stop: still nothing, until it's let go.
        audio.state.controls.set_record(Record::Held);
        audio.controls(|_| {});
        (0..10).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert_eq!(recorded(&audio), Some(200), "neither the call's sound nor what came after");
        audio.end_recording();
        assert!(audio.may_send());
        // From before that, or right after, when what was playing may still be heard.
        hand_over(&audio, Duration::from_secs(1));
        hand_over(&audio, Duration::ZERO);
        audio.set_push_to_talk(false);
        audio.set_push_to_talk(true);
        hand_over(&audio, Duration::ZERO);
        assert_eq!(packets(&sent), 0);
        std::thread::sleep(QUIET_AFTER + Duration::from_millis(50));
        (0..3).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert_eq!(packets(&sent), 4, "with one of silence first");
        // Listening to it holds the call's microphone too.
        audio.hold_microphone();
        (0..3).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert_eq!(packets(&sent), 0);
    }

    /// Recording during a call, in the order the app has it: the microphone isn't closed and opened
    /// again, and the call hears nothing at any step.
    #[test]
    fn recording_in_a_call_keeps_the_microphone_open() {
        let (mut audio, sent) = testable();
        // Hears it whenever the microphone may have to be opened or closed, in place of the control
        // thread.
        let (ctl, asked) = mpsc::channel();
        audio.ctl = ctl;
        let reconciles = || asked.try_iter().filter(|msg| matches!(msg, Ctl::Reconcile)).count();
        type Step = fn(&Audio);
        let record: Step = |a| a.start_recording(1, u64::MAX);
        let (mute, unmute): (Step, Step) = (|a| a.set_transmit(false), |a| a.set_transmit(true));
        let (finish, hold, release): (Step, Step, Step) =
            (|a| a.finish_recording(), |a| a.hold_microphone(), |a| a.end_recording());
        let run = |steps: &[Step]| {
            for (i, step) in steps.iter().enumerate() {
                step(&audio);
                let last = i + 1 == steps.len();
                assert!(!audio.may_send() || last, "step {i}");
                hand_over(&audio, Duration::ZERO);
                assert_eq!(packets(&sent), 0, "step {i}");
            }
            (reconciles(), audio.state.controls.wants_input())
        };
        for (mode, pressed) in [(TransmitMode::VoiceActivity, false), (TransmitMode::PushToTalk, true)] {
            audio.set_mode(mode, -60.0);
            audio.set_push_to_talk(pressed);
            audio.set_transmit(true);
            assert_eq!(reconciles(), 1);
            assert_eq!(run(&[record, mute]), (0, true), "{mode:?}");
            assert_eq!(run(&[unmute, finish, release]), (0, true), "{mode:?}");
            // Muting first gives it up: what this is about.
            assert_eq!(run(&[mute, hold, record]), (2, true));
            // It's full, or the call has to wait: nothing needs the microphone.
            assert_eq!(run(&[hold]), (1, false), "{mode:?}");
            // Another before you talk again.
            assert_eq!(run(&[record]), (1, true), "{mode:?}");
            assert_eq!(run(&[finish]), (1, false), "{mode:?}");
            assert_eq!(run(&[unmute, release]), (1, true), "{mode:?}");
            // Muted all along, so it's only open for the recording.
            audio.set_transmit(false);
            assert_eq!(reconciles(), 1);
            assert_eq!(run(&[record, mute]), (1, true), "{mode:?}");
            assert_eq!(run(&[mute, finish, release]), (1, false), "{mode:?}");
            assert!(!audio.may_send());
        }
        // After all that the call goes on.
        audio.set_transmit(true);
        std::thread::sleep(QUIET_AFTER + Duration::from_millis(50));
        (0..3).for_each(|_| hand_over(&audio, Duration::ZERO));
        assert!(packets(&sent) >= 3);
    }

    /// A full recording is handed over by itself, and what's said after that goes nowhere.
    #[test]
    fn a_full_recording_leaves_the_microphone_held() {
        let (tx, events) = mpsc::channel();
        let settings = AudioSettings { input_device: Some("no such microphone".into()), ..Default::default() };
        let tx = Mutex::new(tx);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let audio = Audio::start(settings, move |event| tx.lock().unwrap().send(event).unwrap(), {
            let sent = sent.clone();
            move |datagram| sent.lock().unwrap().push(datagram)
        });
        audio.set_transmit(true);
        audio.start_recording(7, crate::voice_message::LEAST_BYTES);
        (0..1000).for_each(|_| hand_over(&audio, Duration::ZERO));
        let recordings: Vec<_> = events
            .try_iter()
            .filter_map(|event| if let AudioEvent::Recorded(recording) = event { Some(recording) } else { None })
            .collect();
        assert_eq!(recordings.len(), 1);
        assert!(recordings[0].full && recordings[0].run == 7 && recordings[0].ms() > 1000);
        audio.finish_recording();
        assert!(!events.try_iter().any(|event| matches!(event, AudioEvent::Recorded(_))), "it came already");
        assert_eq!(packets(&sent), 0);
    }

    /// A microphone that can't be opened is reported once, and again for each test of it.
    #[test]
    fn a_missing_microphone_is_reported_to_every_test() {
        let (_, mut control, _, errors) = by_hand(AudioSettings::default());
        let events = control.state.events.clone();
        let missing = AudioEvent::MicError("no microphone".into());
        control.input.failed(true, "no microphone".into(), &events);
        control.input.failed(true, "no microphone".into(), &events);
        assert_eq!(*errors.lock().unwrap(), std::slice::from_ref(&missing));
        assert!(!control.input.due());
        control.handle(Ctl::Monitoring);
        assert!(control.input.due(), "tried again at once");
        control.input.failed(true, "no microphone".into(), &events);
        assert_eq!(*errors.lock().unwrap(), [missing.clone(), missing]);
    }

    /// The old device fails just as another is chosen, and says so once that one is open.
    #[test]
    fn a_stream_that_failed_doesnt_close_the_next_one() {
        fn slot(control: &mut Control, input: bool) -> &mut Slot {
            if input { &mut control.input } else { &mut control.output }
        }
        let (_, mut control, _, errors) = by_hand(AudioSettings::default());
        for input in [true, false] {
            let failed = |id| Ctl::StreamFailed { input, id, error: "it stopped".into() };
            slot(&mut control, input).opened(2, device::Open::nothing());
            control.handle(failed(1));
            assert!(slot(&mut control, input).stream.is_some() && errors.lock().unwrap().is_empty());
            control.handle(failed(2));
            assert!(slot(&mut control, input).stream.is_none());
            assert_eq!(std::mem::take(&mut *errors.lock().unwrap()).len(), 1);
        }
    }

    /// A sound server that restarts leaves streams open that nothing happens on any more.
    #[test]
    fn a_stream_that_stops_without_a_word_is_opened_again() {
        let (_, mut control, _, errors) = by_hand(AudioSettings::default());
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        control.input.opened(1, device::Open::nothing());
        control.output.opened(2, device::Open::nothing());
        for secs in 1..=10 {
            control.input.stream.as_ref().unwrap().1.call();
            control.output.stream.as_ref().unwrap().1.call();
            control.close_stalled(at(secs));
        }
        // Only the speakers go on.
        control.close_stalled(at(12));
        assert!(control.input.stream.is_some(), "it may just be busy");
        control.output.stream.as_ref().unwrap().1.call();
        control.close_stalled(at(13));
        assert!(control.input.stream.is_none() && control.input.due(), "opened again at once");
        assert!(control.output.stream.is_some());
        assert!(errors.lock().unwrap().is_empty(), "nothing to tell anyone yet");
    }

    /// Said once, however often it's tried again, until it has worked.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_stream_that_never_does_anything_is_reported_once() {
        let (_, mut control, _, errors) = by_hand(AudioSettings::default());
        let later = || Instant::now() + STALLED + Duration::from_secs(1);
        for id in 1..=3 {
            control.output.opened(id, device::Open::nothing());
            control.close_stalled(later());
            assert!(control.output.stream.is_none() && !control.output.due(), "not at once");
            assert_eq!(errors.lock().unwrap().len(), 1);
        }
        control.output.opened(4, device::Open::nothing());
        control.output.stream.as_ref().unwrap().1.call();
        control.close_stalled(Instant::now());
        control.output.opened(5, device::Open::nothing());
        control.close_stalled(later());
        assert_eq!(errors.lock().unwrap().len(), 2);
    }

    /// An engine without its control thread, and what it reports.
    fn by_hand(settings: AudioSettings) -> (Audio, Control, Receiver<Ctl>, Arc<Mutex<Vec<AudioEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::new({
            let events = events.clone();
            move |event| events.lock().unwrap().push(event)
        });
        let state = Arc::new(State::new(&settings, sink, Arc::new(|_| {})));
        let (ctl, messages) = mpsc::channel();
        let control = Control::new(state.clone(), ctl.clone(), None, None);
        (Audio { state, ctl }, control, messages, events)
    }

    impl Control {
        /// As if a microphone had opened.
        fn opened(&mut self, channels: usize) {
            let enhancer = self.enhancer(channels);
            self.state.microphone.lock().unwrap().processor.set_enhancer(enhancer);
            self.channels = Some(channels);
            self.reconcile_strong();
        }

        /// Handles messages until strong noise suppression has been loaded, or has not.
        fn until_loaded(&mut self, messages: &Receiver<Ctl>) {
            self.reconcile_strong();
            while matches!(self.strong, Loaded::Loading) {
                let msg = messages.recv_timeout(Duration::from_secs(60)).expect("nothing more happens");
                self.handle(msg);
            }
            // Tests don't go by how busy the computer is.
            if let Loaded::Yes(strong) = std::mem::replace(&mut self.strong, Loaded::No) {
                self.strong = Loaded::Yes(strong.offline());
            }
            self.reconcile_strong();
        }

        fn in_use(&self) -> bool {
            self.state.microphone.lock().unwrap().processor.strong_state().0
        }

        fn is_loaded(&self) -> bool {
            matches!(self.strong, Loaded::Yes(_))
        }
    }

    fn strong() -> AudioSettings {
        AudioSettings { noise_suppression: NoiseSuppression::Strong, ..Default::default() }
    }

    #[test]
    fn strong_is_loaded_only_while_its_wanted() {
        let (audio, mut control, messages, _) = by_hand(AudioSettings::default());
        control.opened(1);
        assert!(matches!(control.strong, Loaded::No));
        audio.set_cleanup(true, NoiseSuppression::Strong);
        control.until_loaded(&messages);
        assert!(control.is_loaded() && control.in_use());
        // Switched off: freed once it has faded out.
        (0..80).for_each(|_| hand_over(&audio, Duration::ZERO));
        audio.set_cleanup(true, NoiseSuppression::Standard);
        control.reconcile_strong();
        assert!(!control.is_loaded() && control.in_use() && control.faded_at.is_some(), "looked at again soon");
        (0..2).for_each(|_| hand_over(&audio, Duration::ZERO));
        control.reconcile_strong();
        assert!(!control.in_use() && control.faded_at.is_none());

        // Switched off again before it was loaded.
        audio.set_cleanup(true, NoiseSuppression::Strong);
        control.reconcile_strong();
        audio.set_cleanup(true, NoiseSuppression::Off);
        control.until_loaded(&messages);
        assert!(!control.is_loaded() && !control.in_use());
    }

    /// Muting closes the microphone. The next one has strong from its first block, whatever its
    /// shape, and it has heard nothing of what the last one did.
    #[test]
    fn strong_is_there_when_the_microphone_opens_again() {
        let (audio, mut control, messages, _) = by_hand(strong());
        control.until_loaded(&messages);
        assert!(control.is_loaded() && !control.in_use(), "loaded before there's a microphone");
        let expected = {
            let mut first = Enhancer::new(1, Mixer::new().played());
            assert!(first.set_strong(Strong::load(1).unwrap().offline()).is_none());
            hear(&mut first)
        };
        for channels in [1, 2, 1] {
            control.opened(channels);
            assert!(control.in_use() && control.is_loaded() && control.faded_at.is_none());
            (0..50).for_each(|_| hand_over(&audio, Duration::ZERO));
            control.stop_processor();
            assert!(!control.in_use() && control.is_loaded(), "freed, and ready for the next");
        }
        assert!(hear(&mut control.enhancer(1)) == expected);
    }

    /// What becomes of half a second of a tone.
    fn hear(enhancer: &mut Enhancer) -> Vec<f32> {
        let mut audio: Vec<f32> = (0..24_000).map(|i| 0.3 * (i as f32 * 0.06).sin()).collect();
        enhancer.process(&mut audio, false, NoiseSuppression::Strong);
        audio
    }

    #[test]
    fn strong_that_gave_up_is_only_tried_again_when_asked_for() {
        let (audio, mut control, messages, events) = by_hand(strong());
        control.opened(1);
        control.until_loaded(&messages);
        audio.state.emit(Output::StrongGaveUp { too_slow: true });
        assert_eq!(*events.lock().unwrap(), [AudioEvent::StrongSuppressionStopped { too_slow: true }]);
        assert_eq!(audio.state.controls.snapshot().noise_suppression, NoiseSuppression::Standard);
        hand_over(&audio, Duration::ZERO);
        control.reconcile_strong();
        assert!(!control.is_loaded() && !control.in_use());
        // Not by another microphone, nor by changing something else.
        control.stop_processor();
        control.opened(1);
        audio.set_push_to_talk(true);
        control.reconcile_strong();
        assert!(!control.is_loaded() && !control.in_use());
        audio.set_cleanup(true, NoiseSuppression::Strong);
        control.until_loaded(&messages);
        assert!(control.in_use());
        assert_eq!(events.lock().unwrap().len(), 1);
        // Giving up just as something else is asked for doesn't undo that.
        audio.set_cleanup(true, NoiseSuppression::Off);
        audio.state.emit(Output::StrongGaveUp { too_slow: true });
        assert_eq!(audio.state.controls.snapshot().noise_suppression, NoiseSuppression::Off);
    }

    /// The old one is still fading out, so there's nothing to do about it yet, and nobody will
    /// say when there is.
    #[test]
    fn strong_asked_for_again_as_it_gives_up_is_looked_at_again() {
        let (audio, mut control, messages, events) = by_hand(strong());
        control.until_loaded(&messages);
        control.opened(1);
        hand_over(&audio, Duration::ZERO);
        control.state.microphone.lock().unwrap().processor.strong_gives_up_last();
        audio.state.emit(Output::StrongGaveUp { too_slow: true });
        assert_eq!(*events.lock().unwrap(), [AudioEvent::StrongSuppressionStopped { too_slow: true }]);
        audio.set_cleanup(true, NoiseSuppression::Strong);
        control.reconcile_strong();
        let state = |control: &Control| control.state.microphone.lock().unwrap().processor.strong_state();
        assert_eq!(state(&control), (true, true), "still to fade out");
        assert!(control.faded_at.is_some(), "nothing would look again");
        hand_over(&audio, Duration::ZERO);
        control.reconcile_strong();
        assert_eq!(state(&control), (true, false), "another one");
        assert!(control.faded_at.is_none() && control.is_loaded());
    }

    #[test]
    fn strong_that_cant_be_loaded_isnt_tried_over_and_over() {
        let (audio, mut control, messages, events) = by_hand(strong());
        control.strong_loaded(Err("no memory".into()));
        control.reconcile_strong();
        control.opened(1);
        assert!(matches!(control.strong, Loaded::No) && !control.in_use());
        assert_eq!(*events.lock().unwrap(), [AudioEvent::StrongSuppressionStopped { too_slow: false }]);
        audio.set_cleanup(true, NoiseSuppression::Strong);
        control.until_loaded(&messages);
        assert!(control.in_use());
    }
}
