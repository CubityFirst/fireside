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
use crate::enhance::Enhancer;
use crate::microphone::Microphone;
use crate::mixer::Mixer;
use crate::{AudioEvent, AudioSettings, LocalUser, NoiseSuppression, SAMPLE_RATE, Source, TransmitMode};

/// How long to wait before reopening a device that failed.
const RETRY: Duration = Duration::from_secs(3);
/// Speakers opened just for a chime stay open this much longer than the chime, covering
/// device latency.
const CUE_TAIL: Duration = Duration::from_millis(400);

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

    fn set_codec(&self, settings: VoiceSettings) {
        let codec = matches!(settings.codec, VoiceCodec::OpusMusic) as u64;
        self.codec.store(codec << 32 | settings.bitrate as u64, Ordering::Relaxed);
    }

    fn wants_input(&self) -> bool {
        self.transmit.load(Ordering::Relaxed) || self.monitor.load(Ordering::Relaxed)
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
    fn emit(&self, output: Output) {
        match output {
            Output::Datagram(datagram) => (self.outgoing)(datagram),
            Output::Speaking(on) => (self.events)(AudioEvent::LocalSpeaking(on)),
            Output::Level { db, raw_db } => (self.events)(AudioEvent::InputLevel { db, raw_db }),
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
    /// Monitoring started: say so again if the microphone can't be opened.
    Monitoring,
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
        let mixer = Mixer::with_volume(settings.output_volume);
        let processor = Processor::new(VoiceSettings::default(), settings.vad_threshold_db, &mixer);
        let state = Arc::new(State {
            controls: AtomicControls::new(&settings),
            playback: AtomicBool::new(false),
            mixer: Arc::new(Mutex::new(mixer)),
            microphone: Mutex::new(Microphone::new(processor)),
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

    /// Whether anything may be sent now: it's allowed, and the microphone isn't being tested.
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

    /// Takes what the speakers play, and background noise, out of the microphone. Fades in or
    /// out over the next few frames.
    pub fn set_cleanup(&self, echo_cancellation: bool, noise_suppression: NoiseSuppression) {
        self.state.controls.set_cleanup(echo_cancellation, noise_suppression);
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
    stream: Option<device::Open>,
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

    fn opened(&mut self, stream: device::Open) {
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
            Ctl::Monitoring => {
                self.input.reported = false;
                self.input.retry_at = None;
            }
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
    fn stop_processor(&self) {
        let state = &self.state;
        if let Ok(mut microphone) = state.microphone.lock() {
            microphone.processor.stop(&mut |output| state.emit(output));
        }
    }

    /// Opens or closes streams to match what's wanted.
    fn reconcile(&mut self) {
        if !self.state.controls.wants_input() {
            self.close_input();
        } else if self.input.due() {
            let (state, ctl) = (self.state.clone(), self.ctl.clone());
            let prepare = |channels| {
                // Made here even if it's switched off, so that switching it on mid-call costs
                // the callback nothing.
                let played = self.state.mixer.lock().unwrap().played();
                let enhancer = Enhancer::new(channels, played);
                if let Ok(mut microphone) = self.state.microphone.lock() {
                    microphone.processor.set_enhancer(enhancer);
                }
            };
            let opened = device::open_input(
                self.input_device.as_deref(),
                prepare,
                move |captured, format, samples| {
                    if let Ok(mut microphone) = state.microphone.lock() {
                        // Read under the lock, so nothing is sent once `set_transmit` has ended
                        // the burst.
                        let controls = state.controls.snapshot();
                        microphone.captured(captured, format, samples, &controls, &mut |output| state.emit(output));
                    }
                },
                move |e| report(&ctl, true, e),
            );
            match opened {
                Ok((stream, name)) => {
                    tracing::info!("audio input: {name}");
                    self.input.opened(stream);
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
        let wanted = self.state.playback.load(Ordering::Relaxed) || self.state.controls.hearing();
        if !wanted && self.cue_until.is_none() {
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
                Err(e) => self.output.failed(false, e, &self.state.events),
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
        let audio = Audio::start(settings, |_| {}, {
            let sent = sent.clone();
            move |datagram| sent.lock().unwrap().push(datagram)
        });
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

    /// A microphone that can't be opened is reported once, and again for each test of it.
    #[test]
    fn a_missing_microphone_is_reported_to_every_test() {
        let errors = Arc::new(Mutex::new(Vec::new()));
        let events: EventSink = Arc::new({
            let errors = errors.clone();
            move |event| errors.lock().unwrap().push(event)
        });
        let mixer = Mixer::new();
        let processor = Processor::new(VoiceSettings::default(), -50.0, &mixer);
        let mut control = Control {
            state: Arc::new(State {
                controls: AtomicControls::new(&AudioSettings::default()),
                playback: AtomicBool::new(false),
                mixer: Arc::new(Mutex::new(mixer)),
                microphone: Mutex::new(Microphone::new(processor)),
                events: events.clone(),
                outgoing: Arc::new(|_| {}),
            }),
            ctl: mpsc::channel().0,
            input_device: None,
            output_device: None,
            input: Slot::default(),
            output: Slot::default(),
            cue_until: None,
        };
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
