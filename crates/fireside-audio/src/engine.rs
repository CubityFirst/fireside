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

use crate::capture::{Controls, Output, Processor};
use crate::cues::{self, Cue};
use crate::device;
use crate::mixer::Mixer;
use crate::{LocalUser, SAMPLE_RATE, Source, TransmitMode};

/// How long to wait before reopening a device that failed.
const RETRY: Duration = Duration::from_secs(3);
/// Speakers opened just for a chime stay open this much longer than the chime, covering
/// device latency.
const CUE_TAIL: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    /// You started or stopped transmitting.
    LocalSpeaking(bool),
    /// Microphone level in dBFS, about 16 times a second while monitoring is on.
    InputLevel(f32),
    /// Answer to [`Audio::list_devices`].
    Devices { inputs: Vec<String>, outputs: Vec<String> },
    /// A device couldn't be opened or failed while running. Reported once per failure; the
    /// engine keeps retrying quietly while the device is needed.
    Error(String),
}

/// Initial engine settings.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioSettings {
    pub mode: TransmitMode,
    pub vad_threshold_db: f32,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// Microphone and speaker volume as linear gains, 0.0 to 2.0.
    pub input_volume: f32,
    pub output_volume: f32,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            mode: TransmitMode::VoiceActivity,
            vad_threshold_db: -50.0,
            input_device: None,
            output_device: None,
            input_volume: 1.0,
            output_volume: 1.0,
        }
    }
}

type EventSink = Arc<dyn Fn(AudioEvent) + Send + Sync>;
type PacketSink = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// [`Controls`] as atomics, so the input callback never waits on a lock.
#[derive(Default)]
struct AtomicControls {
    push_to_talk: AtomicBool,
    transmit: AtomicBool,
    monitor: AtomicBool,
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
        controls.input_gain_bits.store(settings.input_volume.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
        controls
    }

    fn set_mode(&self, mode: TransmitMode, threshold_db: f32) {
        self.mode.store(matches!(mode, TransmitMode::PushToTalk) as u8, Ordering::Relaxed);
        self.threshold_bits.store(threshold_db.to_bits(), Ordering::Relaxed);
    }

    fn set_codec(&self, settings: VoiceSettings) {
        let codec = matches!(settings.codec, VoiceCodec::OpusMusic) as u64;
        self.codec.store(codec << 32 | settings.bitrate as u64, Ordering::Relaxed);
    }

    fn wants_input(&self) -> bool {
        self.transmit.load(Ordering::Relaxed) || self.monitor.load(Ordering::Relaxed)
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
    /// Lives across input streams so sequence numbers and bursts carry over a device switch. Only
    /// the input callback locks it while a stream runs; the control thread locks it after
    /// closing one.
    processor: Arc<Mutex<Processor>>,
    events: EventSink,
    outgoing: PacketSink,
}

impl State {
    fn emit(&self, output: Output) {
        match output {
            Output::Datagram(datagram) => (self.outgoing)(datagram),
            Output::Speaking(on) => (self.events)(AudioEvent::LocalSpeaking(on)),
            Output::Level(db) => (self.events)(AudioEvent::InputLevel(db)),
        }
    }
}

enum Ctl {
    /// Something that decides which streams should be open changed.
    Reconcile,
    Devices {
        input: Option<String>,
        output: Option<String>,
    },
    ListDevices,
    /// Keep the speakers open for a chime this long.
    Cue(Duration),
    StreamFailed {
        input: bool,
        error: String,
    },
}

/// Handle to the audio engine. Dropping it stops the engine and closes the devices.
///
/// Devices open lazily: the microphone only while transmitting is allowed or the level monitor
/// is on, the speakers only while playback is on. With no devices at all (CI, headless boxes)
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
        let state = Arc::new(State {
            controls: AtomicControls::new(&settings),
            playback: AtomicBool::new(false),
            mixer: Arc::new(Mutex::new(Mixer::with_volume(settings.output_volume))),
            processor: Arc::new(Mutex::new(Processor::new(VoiceSettings::default(), settings.vad_threshold_db))),
            events: Arc::new(events),
            outgoing: Arc::new(outgoing),
        });
        let (ctl_tx, ctl_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("fireside-audio".into())
            .spawn({
                let (state, ctl) = (state.clone(), ctl_tx.clone());
                // Built on its own thread: cpal streams can't move between threads on every
                // platform.
                move || {
                    let control = Control {
                        state,
                        ctl,
                        input_device: settings.input_device,
                        output_device: settings.output_device,
                        input: Slot::default(),
                        output: Slot::default(),
                        cue_until: None,
                    };
                    control.run(ctl_rx)
                }
            })
            .expect("spawn audio thread");
        Self { state, ctl: ctl_tx }
    }

    /// Runs `f`, then asks the control thread to open or close the microphone if that changed
    /// whether it's needed.
    fn controls(&self, f: impl FnOnce(&AtomicControls)) {
        let before = self.state.controls.wants_input();
        f(&self.state.controls);
        if self.state.controls.wants_input() != before {
            let _ = self.ctl.send(Ctl::Reconcile);
        }
    }

    pub fn set_mode(&self, mode: TransmitMode, vad_threshold_db: f32) {
        self.state.controls.set_mode(mode, vad_threshold_db);
    }

    /// Push-to-talk key pressed or released.
    pub fn set_push_to_talk(&self, pressed: bool) {
        self.state.controls.push_to_talk.store(pressed, Ordering::Relaxed);
    }

    /// Whether the microphone may transmit at all (in a voice channel, not muted or deafened).
    /// Disallowing it ends a talk burst in progress before returning, so the end-of-burst
    /// datagram goes out ahead of anything the caller sends next (e.g. a mute the server would
    /// drop it for).
    pub fn set_transmit(&self, allowed: bool) {
        let was = self.state.controls.transmit.load(Ordering::Relaxed);
        self.controls(|c| c.transmit.store(allowed, Ordering::Relaxed));
        if was && !allowed {
            let state = &self.state;
            if let Ok(mut processor) = state.processor.lock() {
                processor.end(&mut |output| state.emit(output));
            }
        }
    }

    /// Reports [`AudioEvent::InputLevel`] while on, opening the microphone if needed.
    pub fn set_monitor(&self, on: bool) {
        self.controls(|c| c.monitor.store(on, Ordering::Relaxed));
    }

    /// Whether received voice is played (in a voice channel and not deafened).
    pub fn set_playback(&self, on: bool) {
        if self.state.playback.swap(on, Ordering::Relaxed) != on {
            if !on {
                self.state.mixer.lock().unwrap().clear_audio();
            }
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

    /// Device names from [`AudioEvent::Devices`], or `None` for the default: the system default
    /// microphone, and the default communications device for output where the system has one
    /// (Windows), else the system default.
    pub fn set_devices(&self, input: Option<String>, output: Option<String>) {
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
    stream: Option<cpal::Stream>,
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

    fn failed(&mut self, error: String, events: &EventSink) {
        self.stream = None;
        self.retry_at = Some(Instant::now() + RETRY);
        if !self.reported {
            self.reported = true;
            tracing::warn!("audio: {error}");
            events(AudioEvent::Error(error));
        } else {
            tracing::debug!("audio: {error}");
        }
    }

    fn opened(&mut self, stream: cpal::Stream) {
        self.stream = Some(stream);
        self.retry_at = None;
        self.reported = false;
    }

    fn due(&self) -> bool {
        self.stream.is_none() && self.retry_at.is_none_or(|at| Instant::now() >= at)
    }
}

struct Control {
    state: Arc<State>,
    ctl: Sender<Ctl>,
    input_device: Option<String>,
    output_device: Option<String>,
    input: Slot,
    output: Slot,
    /// Keep the speakers open until then for a chime.
    cue_until: Option<Instant>,
}

impl Control {
    fn run(mut self, rx: Receiver<Ctl>) {
        loop {
            let wait = [self.input.retry_at, self.output.retry_at, self.cue_until]
                .into_iter()
                .flatten()
                .min()
                .map_or(Duration::from_secs(60), |at| at.saturating_duration_since(Instant::now()));
            match rx.recv_timeout(wait) {
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.reconcile();
        }
        self.close_input();
    }

    fn handle(&mut self, msg: Ctl) {
        match msg {
            Ctl::Reconcile => {}
            Ctl::Cue(length) => {
                let until = Instant::now() + length + CUE_TAIL;
                self.cue_until = Some(self.cue_until.map_or(until, |at| at.max(until)));
            }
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
            Ctl::StreamFailed { input, error } => {
                let slot = if input { &mut self.input } else { &mut self.output };
                // Only if it's still the stream that failed, not one reopened since.
                if slot.stream.is_some() {
                    slot.failed(error, &self.state.events);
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
    fn stop_processor(&self) {
        let state = &self.state;
        if let Ok(mut processor) = state.processor.lock() {
            processor.stop(&mut |output| state.emit(output));
        }
    }

    /// Opens or closes streams to match what's wanted.
    fn reconcile(&mut self) {
        if !self.state.controls.wants_input() {
            self.close_input();
        } else if self.input.due() {
            let (state, ctl) = (self.state.clone(), self.ctl.clone());
            let opened = device::open_input(
                self.input_device.as_deref(),
                move |rate, channels, samples| {
                    let controls = state.controls.snapshot();
                    // Uncontended while the stream runs; see `State::processor`.
                    if let Ok(mut processor) = state.processor.lock() {
                        processor.push(rate, channels, samples, &controls, &mut |output| state.emit(output));
                    }
                },
                move |e| report(&ctl, true, e),
            );
            match opened {
                Ok((stream, name)) => {
                    tracing::info!("audio input: {name}");
                    self.input.opened(stream);
                }
                Err(e) => self.input.failed(e, &self.state.events),
            }
        }

        if self.cue_until.is_some_and(|at| Instant::now() >= at) {
            self.cue_until = None;
        }
        if !self.state.playback.load(Ordering::Relaxed) && self.cue_until.is_none() {
            self.output.close();
            // Unplayed chimes are stale by the time the speakers open again.
            self.state.mixer.lock().unwrap().clear_cues();
        } else if self.output.due() {
            let ctl = self.ctl.clone();
            match device::open_output(self.output_device.as_deref(), self.state.mixer.clone(), move |e| {
                report(&ctl, false, e)
            }) {
                Ok((stream, name)) => {
                    tracing::info!("audio output: {name}");
                    self.output.opened(stream);
                }
                Err(e) => self.output.failed(e, &self.state.events),
            }
        }
    }
}

fn report(ctl: &Sender<Ctl>, input: bool, error: cpal::Error) {
    if device::is_recoverable(error.kind()) {
        tracing::debug!("audio stream: {error}");
        return;
    }
    let kind = if input { "microphone" } else { "speakers" };
    let _ = ctl.send(Ctl::StreamFailed { input, error: format!("{kind} stopped: {error}") });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_round_trip_through_atomics() {
        let settings = AudioSettings { mode: TransmitMode::PushToTalk, vad_threshold_db: -37.5, ..Default::default() };
        let c = AtomicControls::new(&settings);
        let music = VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 128_000 };
        c.set_codec(music);
        c.transmit.store(true, Ordering::Relaxed);
        let snap = c.snapshot();
        assert_eq!(snap.mode, TransmitMode::PushToTalk);
        assert_eq!(snap.threshold_db, -37.5);
        assert_eq!(snap.codec, music);
        assert!(snap.transmit && !snap.monitor && !snap.push_to_talk);
        assert!(c.wants_input());
    }

    /// No device is touched until something needs one, so this works on headless machines.
    #[test]
    fn starts_and_stops_without_opening_devices() {
        let audio = Audio::start(AudioSettings::default(), |_| {}, |_| {});
        audio.set_local_user("uid".into(), LocalUser { muted: true, volume: 0.0 });
        audio.push(Source { server: 1, session: 1 }, 0, &[1, 2, 3]);
        audio.set_codec(VoiceSettings::default());
        drop(audio);
    }
}
