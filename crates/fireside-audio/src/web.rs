//! The engine in a browser: Web Audio in place of cpal. An `AudioWorklet` hands the page the
//! microphone 20 ms at a time and plays back the mix the page hands it, and those ticks are the
//! engine's clock. Capture, Opus and the mixer run on the page, the same code as on desktops.
//!
//! The browser's own echo cancellation, noise suppression and gain control clean up the
//! microphone first, so ours (`enhance`) isn't built here. The first two can be switched off;
//! browsers don't reliably change them on an open microphone, so it's asked for again and
//! takes over from the old one once it's open. It always uses the default devices: browsers pick
//! them, and ask permission for the microphone the first time it opens.
//!
//! Everything runs on the page's one thread, so the state is an `Rc<RefCell<_>>`.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use fireside_proto::VoiceSettings;
use js_sys::{Array, Float32Array, Object, Reflect};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AudioContext, AudioContextOptions, AudioContextState, AudioWorkletNode, AudioWorkletNodeOptions, Blob,
    BlobPropertyBag, MediaStream, MediaStreamAudioSourceNode, MediaStreamConstraints, MediaStreamTrack, MessageEvent,
    Url,
};

use crate::capture::{Controls, Output, Processor, Record, Takes};
use crate::cues::{self, Cue};
use crate::mixer::{Mixer, TICK_LEN};
use crate::stream_sound::StreamSounds;
use crate::voice_message::{End, Player, QUIET_AFTER, Recorder, VoiceMessage};
use crate::web_state::{self, Answer, Cleanup, Generations, Requests, Setup};
use crate::{
    AudioDevice, AudioEvent, AudioSettings, FRAME_MS, FRAME_SAMPLES, LocalUser, NoiseSuppression, SAMPLE_RATE, Source,
    TransmitMode,
};

/// Mixed ticks the worklet should hold: enough to ride out a busy page without adding much delay.
const TARGET_BUFFERED: u64 = 3;
/// Ticks the speakers stay on after a chime, covering output latency.
const CUE_TAIL_TICKS: usize = 20;
/// How far a voice message has played is said every so many ms.
const PLAYING_EVERY_MS: u32 = 100;

/// The worklet: collects the microphone into 20 ms frames for the page, and plays the stereo
/// ticks the page sends. The frame is `null` when no microphone is connected. Told of a new
/// generation (see [`Generations`]), it starts another frame, which the next tick cuts short; the
/// ticks go on as they were.
const WORKLET: &str = r#"
class FiresideIo extends AudioWorkletProcessor {
  constructor() {
    super();
    this.frame = new Float32Array(FRAME);
    this.filled = 0;
    this.heard = false;
    this.generation = 0;
    this.ticks = 0;
    this.queue = [];
    this.head = null;
    this.at = 0;
    this.finished = 0;
    this.port.onmessage = (e) => {
      if (e.data === "clear") {
        this.finished += this.queue.length + (this.head ? 1 : 0);
        this.queue = [];
        this.head = null;
      } else if (e.data.generation) {
        this.filled = 0;
        this.heard = false;
        this.generation = e.data.generation;
      } else {
        this.queue.push(e.data);
      }
    };
  }
  process(inputs, outputs) {
    const mic = inputs[0] && inputs[0][0];
    const left = outputs[0][0];
    const right = outputs[0][1] || left;
    if (mic) this.heard = true;
    for (let i = 0; i < left.length; i++) {
      this.frame[this.filled++] = mic ? mic[i] : 0;
      if (++this.ticks === FRAME) {
        const input = this.heard ? this.frame.slice(0, this.filled) : null;
        const { generation, finished } = this;
        this.port.postMessage({ input, generation, finished }, input ? [input.buffer] : []);
        this.filled = 0;
        this.ticks = 0;
        this.heard = !!mic;
      }
      if (!this.head && this.queue.length) { this.head = this.queue.shift(); this.at = 0; }
      if (this.head) {
        left[i] = this.head[this.at];
        right[i] = this.head[this.at + 1];
        this.at += 2;
        if (this.at >= this.head.length) { this.head = null; this.finished++; }
      } else {
        left[i] = 0;
        right[i] = 0;
      }
    }
    return true;
  }
}
registerProcessor("fireside-io", FiresideIo);
"#;

/// Handle to the audio engine. Every method returns straight away.
pub struct Audio {
    inner: Rc<RefCell<Inner>>,
}

struct Inner {
    controls: Controls,
    playback: bool,
    mixer: Mixer,
    processor: Processor,
    events: Rc<dyn Fn(AudioEvent)>,
    outgoing: Rc<dyn Fn(Vec<u8>)>,
    /// Ticks the speakers stay on for a chime while playback is off.
    cue_ticks: usize,
    /// How far the voice message being played was, as last reported.
    message_ms: Option<u32>,
    /// Nothing captured before then goes to a call, in ms by the page's clock.
    quiet_until: f64,
    device: Device,
    /// To hand the async setup a way back.
    me: Weak<RefCell<Inner>>,
}

struct Mic {
    stream: MediaStream,
    source: MediaStreamAudioSourceNode,
    /// Hears about the microphone being unplugged, or permission being taken away.
    _on_ended: Closure<dyn FnMut()>,
}

impl Mic {
    fn close(self) {
        let _ = self.source.disconnect();
        stop_tracks(&self.stream);
    }
}

/// Lets go of a microphone. Its tracks don't report ending when it's us who end them.
fn stop_tracks(stream: &MediaStream) {
    for track in stream.get_tracks().iter() {
        track.unchecked_into::<MediaStreamTrack>().stop();
    }
}

struct Device {
    context: Option<Context>,
    setup: Setup,
    mic: Option<Mic>,
    requests: Requests,
    generations: Generations,
}

struct Context {
    context: AudioContext,
    node: AudioWorkletNode,
    /// Mixed ticks sent to the worklet. Less the ticks it reports finished (played or cleared),
    /// that's what it still holds, which messages queued while the page was busy can't say.
    sent: u64,
    _on_tick: Closure<dyn FnMut(MessageEvent)>,
}

impl Audio {
    /// Starts the engine. `events` gets [`AudioEvent`]s; `outgoing` gets each voice datagram to
    /// send (already in the client-to-server layout). Nothing opens until it's needed.
    pub fn start(
        settings: AudioSettings,
        events: impl Fn(AudioEvent) + 'static,
        outgoing: impl Fn(Vec<u8>) + 'static,
    ) -> Self {
        let controls = Controls {
            mode: settings.mode,
            threshold_db: settings.vad_threshold_db,
            input_gain: settings.input_volume.clamp(0.0, 2.0),
            ..Controls::default()
        };
        let mixer = Mixer::with_volume(settings.output_volume);
        let processor = Processor::new(VoiceSettings::default(), settings.vad_threshold_db, &mixer);
        let cleanup = Cleanup::new(settings.echo_cancellation, settings.noise_suppression);
        let inner = Rc::new_cyclic(|me| {
            RefCell::new(Inner {
                controls,
                playback: false,
                mixer,
                processor,
                events: Rc::new(events),
                outgoing: Rc::new(outgoing),
                cue_ticks: 0,
                message_ms: None,
                quiet_until: 0.0,
                device: Device {
                    context: None,
                    setup: Setup::default(),
                    mic: None,
                    requests: Requests::new(cleanup),
                    generations: Generations::default(),
                },
                me: me.clone(),
            })
        });
        Self { inner }
    }

    /// Runs `f`, then opens or closes the devices to match. If nothing may be sent any more, that
    /// goes for sound on its way too, and a talk burst has ended once this returns.
    fn update(&self, f: impl FnOnce(&mut Inner)) {
        let mut outputs = Vec::new();
        {
            let mut inner = self.inner.borrow_mut();
            f(&mut inner);
            inner.controls_changed(&mut outputs);
            outputs.extend(inner.reconcile());
        }
        self.inner.borrow().emit(outputs);
    }

    pub fn set_mode(&self, mode: TransmitMode, vad_threshold_db: f32) {
        self.update(|i| {
            i.controls.mode = mode;
            i.controls.threshold_db = vad_threshold_db;
        });
    }

    /// Push-to-talk key pressed or released.
    pub fn set_push_to_talk(&self, pressed: bool) {
        self.update(|i| i.controls.push_to_talk = pressed);
    }

    /// Whether the microphone may transmit at all (in a voice channel, not muted or deafened).
    /// Disallowing it ends a talk burst in progress before returning.
    pub fn set_transmit(&self, allowed: bool) {
        self.update(|i| i.controls.transmit = allowed);
    }

    /// Whether anything may be sent now: it's allowed, and the microphone isn't being tested or
    /// recorded.
    pub fn may_send(&self) -> bool {
        self.inner.borrow().controls.may_send()
    }

    /// Reports [`AudioEvent::InputLevel`] while on, opening the microphone if needed. Nothing is
    /// sent meanwhile, whatever [`Self::set_transmit`] says.
    pub fn set_monitor(&self, on: bool) {
        self.update(|i| {
            i.controls.monitor = on;
            if on {
                // Try again even if it failed before: either it works, or the test hears why not.
                i.device.requests.retry();
                i.device.setup.retry();
            }
            i.mixer.clear_heard();
        });
    }

    /// Plays your own microphone on the speakers while monitoring is on, as others would hear
    /// it. Nothing is sent anywhere for it.
    pub fn set_hear(&self, on: bool) {
        self.update(|i| {
            i.controls.hear = on;
            i.mixer.clear_heard();
        });
    }

    /// Records a voice message from now on, of at most `max_bytes`, opening the microphone if
    /// needed: whatever it hears, without voice activity or push-to-talk. Nothing is sent
    /// meanwhile, whatever [`Self::set_transmit`] says. Reports [`AudioEvent::Recording`] with
    /// this `run`, and [`AudioEvent::Recorded`] when there's no room for more, still sending
    /// nothing.
    pub fn start_recording(&self, run: u64, max_bytes: u64) {
        self.update(|i| i.controls.record = Record::Held);
        self.update(|i| {
            i.processor.record(Some(Recorder::new(run, max_bytes)));
            i.controls.record = Record::On;
            i.device.requests.retry();
            i.device.setup.retry();
        });
    }

    /// Stops recording and answers with [`AudioEvent::Recorded`], unless it came already. Nothing
    /// is sent until [`Self::end_recording`].
    pub fn finish_recording(&self) {
        let mut outputs = Vec::new();
        self.update(|i| {
            if i.controls.record == Record::On {
                i.controls.record = Record::Held;
            }
            i.processor.finish_recording(&mut |output| outputs.push(output));
        });
        self.inner.borrow().emit(outputs);
    }

    /// Sends nothing until [`Self::end_recording`]: a recording that hasn't been sent is playing.
    pub fn hold_microphone(&self) {
        self.update(|i| i.controls.record = Record::Held);
    }

    /// Drops what's being recorded, if anything is, and lets the microphone go to a call again.
    /// Nothing captured before this does, nor for a moment after.
    pub fn end_recording(&self) {
        self.update(|i| {
            if i.controls.record != Record::Off {
                i.quiet_until = js_sys::Date::now() + QUIET_AFTER.as_millis() as f64;
            }
            i.controls.record = Record::Off;
            i.processor.record(None);
        });
    }

    /// Plays a voice message from `from_ms` on, in place of any other, opening the speakers for
    /// it. Reports [`AudioEvent::MessagePlaying`] and [`AudioEvent::MessageEnded`] with this `run`.
    pub fn play_message(&self, run: u64, message: Arc<VoiceMessage>, from_ms: u32) {
        self.update(|i| {
            i.mixer.set_message(Some(Player::new(run, message, from_ms)));
            i.message_ms = None;
            i.device.setup.retry();
        });
    }

    pub fn stop_message(&self) {
        self.update(|i| {
            if i.mixer.set_message(None).is_some() && !i.playback && i.cue_ticks == 0 {
                i.clear_worklet();
            }
        });
    }

    /// What the browser should take out of the microphone: what the speakers play, and
    /// background noise.
    pub fn set_cleanup(&self, echo_cancellation: bool, noise_suppression: NoiseSuppression) {
        self.update(|i| i.device.requests.set_cleanup(Cleanup::new(echo_cancellation, noise_suppression)));
    }

    /// Whether received voice is played (in a voice channel and not deafened).
    pub fn set_playback(&self, on: bool) {
        self.update(|i| {
            if i.playback && !on {
                i.mixer.clear_audio();
                i.clear_worklet();
            }
            i.playback = on;
            i.mixer.play_stream_sounds(on);
        });
    }

    /// Codec settings of the channel being transmitted to. Applied from the next frame.
    pub fn set_codec(&self, settings: VoiceSettings) {
        self.update(|i| i.controls.codec = settings);
    }

    /// Microphone and speaker volume as linear gains, 0.0 to 2.0.
    pub fn set_volumes(&self, input: f32, output: f32) {
        self.update(|i| {
            i.controls.input_gain = input.clamp(0.0, 2.0);
            i.mixer.set_volume(output);
        });
    }

    /// The browser picks the devices, so there's nothing to choose.
    pub fn set_devices(&self, _input: Option<AudioDevice>, _output: Option<AudioDevice>) {}

    /// Plays a chime, opening the speakers for it if voice playback is off.
    pub fn play_cue(&self, cue: Cue) {
        let samples = cues::samples(cue);
        self.update(|i| {
            i.cue_ticks = i.cue_ticks.max(samples.len().div_ceil(FRAME_SAMPLES) + CUE_TAIL_TICKS);
            i.mixer.play_cue(&samples);
        });
    }

    /// Plays a soundboard sound (48 kHz interleaved stereo) at the local volume of whoever played
    /// it (`None` for yourself), opening the speakers for it. False if they're muted here.
    pub fn play_sound(&self, stereo: &[f32], from: Option<Source>) -> bool {
        let mut audible = false;
        self.update(|i| {
            audible = i.mixer.play_sound(stereo, from);
            if audible {
                i.cue_ticks = i.cue_ticks.max((stereo.len() / 2).div_ceil(FRAME_SAMPLES) + CUE_TAIL_TICKS);
            }
        });
        audible
    }

    /// Answers with [`AudioEvent::Devices`]: empty, as the browser picks the devices.
    pub fn list_devices(&self) {
        let events = self.inner.borrow().events.clone();
        events(AudioEvent::Devices { inputs: Vec::new(), outputs: Vec::new() });
    }

    /// Local mute and volume (0.0 to 2.0) for one person, by UID.
    pub fn set_local_user(&self, uid: String, user: LocalUser) {
        self.inner.borrow_mut().mixer.set_user(uid, user);
    }

    /// Records who a sender is, so their per-UID settings apply.
    pub fn set_source_uid(&self, source: Source, uid: String) {
        self.inner.borrow_mut().mixer.set_uid(source, uid);
    }

    /// Where to play the sounds of screen shares. They follow [`Self::set_playback`].
    pub fn stream_sounds(&self) -> StreamSounds {
        self.inner.borrow().mixer.stream_sounds()
    }

    /// Forgets a sender who left.
    pub fn remove_source(&self, source: Source) {
        self.inner.borrow_mut().mixer.remove(source);
    }

    /// Forgets every sender on a server whose connection ended.
    pub fn remove_server(&self, server: u64) {
        self.inner.borrow_mut().mixer.remove_server(server);
    }

    /// Queues a received voice frame for playback. Dropped while playback is off.
    pub fn push(&self, source: Source, seq: u16, opus: &[u8]) {
        let mut inner = self.inner.borrow_mut();
        if inner.playback {
            inner.mixer.push(source, seq, opus);
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        let mut inner = self.inner.borrow_mut();
        inner.close_mic();
        inner.close_context();
    }
}

/// Devices in the browser: none, it picks them.
pub fn list_devices() -> (Vec<AudioDevice>, Vec<AudioDevice>) {
    (Vec::new(), Vec::new())
}

impl Inner {
    fn wants_output(&self) -> bool {
        self.playback || self.cue_ticks > 0 || self.mixer.message().is_some()
    }

    /// Tells sound captured from now on from what came before, if it goes somewhere else.
    fn controls_changed(&mut self, outputs: &mut Vec<Output>) {
        let takes = self.controls.takes();
        let changed = self.device.generations.takes(takes);
        if let Some(generation) = changed {
            self.stay_quiet();
            self.announce(generation);
        }
        if changed.is_some() || takes == Takes::Nothing {
            self.processor.close(&mut |output| outputs.push(output));
        }
    }

    fn announce(&self, generation: u32) {
        let message = Object::new();
        let _ = Reflect::set(&message, &"generation".into(), &generation.into());
        self.post(&message);
    }

    fn post(&self, message: &JsValue) {
        if let Some(context) = &self.device.context
            && let Ok(port) = context.node.port()
        {
            let _ = port.post_message(message);
        }
    }

    fn emit(&self, outputs: Vec<Output>) {
        for output in outputs {
            match output {
                Output::Datagram(datagram) => (self.outgoing)(datagram),
                Output::Speaking(on) => (self.events)(AudioEvent::LocalSpeaking(on)),
                Output::Level { db, raw_db } => (self.events)(AudioEvent::InputLevel { db, raw_db }),
                Output::Recording(progress) => (self.events)(AudioEvent::Recording(progress)),
                Output::Recorded(recording) => (self.events)(AudioEvent::Recorded(recording)),
            }
        }
    }

    fn error(&self, message: String) {
        tracing::warn!("audio: {message}");
        (self.events)(AudioEvent::Error(message));
    }

    fn mic_error(&self, message: String) {
        tracing::warn!("audio: {message}");
        (self.events)(AudioEvent::MicError(message));
    }

    /// Opens or closes the context and microphone to match what's wanted. Returns what closing
    /// the microphone produced (the end of a talk burst).
    fn reconcile(&mut self) -> Vec<Output> {
        let mut outputs = Vec::new();
        self.device.requests.want(self.controls.wants_input());
        if !self.controls.wants_input() && self.close_mic() {
            self.processor.stop(&mut |output| outputs.push(output));
        }
        // Only worklet ticks count a chime down, so with audio failed one would keep it wanted
        // (and the failure latched) for good.
        if self.device.setup == Setup::Failed && self.cue_ticks > 0 {
            self.cue_ticks = 0;
            self.mixer.clear_cues();
        }
        if !self.controls.wants_input() && !self.wants_output() {
            self.device.setup.retry();
            self.close_context();
            return outputs;
        }
        if let Some(context) = &self.device.context {
            // Browsers start a context suspended until the page has been interacted with.
            if context.context.state() == AudioContextState::Suspended {
                let _ = context.context.resume();
            }
            if let Some(cleanup) = self.device.requests.next() {
                wasm_bindgen_futures::spawn_local(open_mic(self.me.clone(), cleanup));
            }
        } else if self.device.setup.start() {
            wasm_bindgen_futures::spawn_local(open_context(self.me.clone()));
        }
        outputs
    }

    /// Returns whether a microphone was open.
    fn close_mic(&mut self) -> bool {
        let Some(mic) = self.device.mic.take() else { return false };
        mic.close();
        self.device.requests.closed();
        self.mic_changed(0);
        true
    }

    /// One microphone's sound never passes for the next one's.
    fn mic_changed(&mut self, delay: usize) {
        let generation = self.device.generations.restart(delay);
        self.stay_quiet();
        self.announce(generation);
    }

    /// Leaves out what a call mustn't hear yet of a new generation.
    fn stay_quiet(&mut self) {
        if self.controls.takes() == Takes::Call {
            // The clock can be set back.
            let ms = (self.quiet_until - js_sys::Date::now()).clamp(0.0, QUIET_AFTER.as_millis() as f64);
            self.device.generations.wait((ms * f64::from(SAMPLE_RATE) / 1000.0).ceil() as usize);
        }
    }

    fn close_context(&mut self) {
        if let Some(context) = self.device.context.take() {
            context.node.port().map(|port| port.set_onmessage(None)).ok();
            let _ = context.context.close();
            self.device.setup = Setup::Idle;
        }
    }

    fn clear_worklet(&self) {
        self.post(&"clear".into());
    }

    /// The microphone's sound, from the worklet.
    fn heard(&mut self, samples: &[f32], generation: u32) -> Vec<Output> {
        let mut outputs = Vec::new();
        if self.device.mic.is_some()
            && let Some(refused) = self.device.generations.accept(generation, samples.len())
        {
            let controls = self.controls;
            self.processor.push_captured((SAMPLE_RATE, 1), samples, refused, &controls, &mut |output| {
                outputs.push(output);
            });
        }
        outputs
    }

    /// One 20 ms tick from the worklet. `finished` is how many mixed ticks it had played or
    /// cleared when it sent this.
    fn tick(&mut self, finished: u64) -> Vec<Output> {
        if self.wants_output() || (self.controls.monitor && self.controls.hear) {
            // Keep a few ticks queued in the worklet. A message that waited while the page was
            // busy undercounts what has played, so it can only hold back a tick, never pile
            // up delay.
            let sent = self.device.context.as_ref().map_or(0, |c| c.sent);
            let held = sent.saturating_sub(finished);
            let after = self.device.context.as_ref().map_or(std::time::Duration::ZERO, |c| latency(&c.context));
            for queued in held..TARGET_BUFFERED {
                self.mixer.set_delay(after + std::time::Duration::from_millis(queued * u64::from(FRAME_MS)));
                let mut tick = vec![0.0f32; TICK_LEN];
                self.mixer.render(&mut tick);
                self.send_tick(&tick);
            }
        }
        self.report_message();
        if self.cue_ticks > 0 {
            self.cue_ticks -= 1;
            if self.cue_ticks == 0 && !self.playback {
                self.mixer.clear_cues();
            }
        }
        self.reconcile()
    }

    /// Says how far the voice message being played is, or that it ended.
    fn report_message(&mut self) {
        let Some((run, ms, end)) = self.mixer.message() else { return };
        if end.is_some() || self.message_ms.is_none_or(|last| ms.abs_diff(last) >= PLAYING_EVERY_MS) {
            self.message_ms = Some(ms);
            (self.events)(AudioEvent::MessagePlaying { run, ms });
        }
        let Some(end) = end else { return };
        self.mixer.set_message(None);
        if end == End::Finished {
            // Until the last of it has been heard.
            self.cue_ticks = self.cue_ticks.max(CUE_TAIL_TICKS);
        }
        (self.events)(AudioEvent::MessageEnded { run, end });
    }

    fn send_tick(&mut self, tick: &[f32]) {
        let Some(context) = &mut self.device.context else { return };
        let Ok(port) = context.node.port() else { return };
        let array = Float32Array::from(tick);
        if port.post_message_with_transferable(&array, &Array::of1(&array.buffer())).is_ok() {
            context.sent += 1;
        }
    }
}

/// Sets up the context and worklet, then hands them to the engine.
async fn open_context(me: Weak<RefCell<Inner>>) {
    let opened = context().await;
    let Some(inner) = me.upgrade() else {
        if let Ok((context, _)) = opened {
            let _ = context.close();
        }
        return;
    };
    let mut guard = inner.borrow_mut();
    match opened {
        Ok((context, node)) => {
            let on_tick = {
                let me = me.clone();
                Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
                    let Some(inner) = me.upgrade() else { return };
                    let data = event.data();
                    let get = |key: &str| Reflect::get(&data, &key.into()).unwrap_or_default();
                    let number = |key| get(key).as_f64().unwrap_or(0.0);
                    let mut outputs = Vec::new();
                    if let Ok(input) = get("input").dyn_into::<Float32Array>() {
                        let generation = number("generation") as u32;
                        outputs = inner.borrow_mut().heard(&input.to_vec(), generation);
                    }
                    outputs.extend(inner.borrow_mut().tick(number("finished") as u64));
                    inner.borrow().emit(outputs);
                })
            };
            if let Ok(port) = node.port() {
                port.set_onmessage(Some(on_tick.as_ref().unchecked_ref()));
            }
            guard.device.context = Some(Context { context, node, sent: 0, _on_tick: on_tick });
            guard.mic_changed(0);
        }
        Err(e) => {
            let (input, output) = (guard.controls.wants_input(), guard.wants_output());
            let tell = guard.device.setup.fail(input, output);
            let message = format!("couldn't start audio: {e}");
            if tell.speakers {
                guard.error(message.clone());
            }
            if tell.microphone {
                guard.mic_error(message);
            }
        }
    }
    let outputs = guard.reconcile();
    drop(guard);
    inner.borrow().emit(outputs);
}

/// How long the browser and its device take to play what the worklet puts out, where it says.
fn latency(context: &AudioContext) -> std::time::Duration {
    let secs = |name: &str| js_sys::Reflect::get(context, &name.into()).ok().and_then(|v| v.as_f64()).unwrap_or(0.0);
    let total = secs("baseLatency") + secs("outputLatency");
    // Some report nonsense until playback is under way.
    std::time::Duration::from_secs_f64(if total.is_finite() { total.clamp(0.0, 0.5) } else { 0.0 })
}

async fn context() -> Result<(AudioContext, AudioWorkletNode), String> {
    let options = AudioContextOptions::new();
    options.set_sample_rate(SAMPLE_RATE as f32);
    options.set_latency_hint(&"interactive".into());
    let context = AudioContext::new_with_context_options(&options).map_err(js_message)?;
    if context.sample_rate() as u32 != SAMPLE_RATE {
        let _ = context.close();
        return Err(format!("this browser won't play audio at {SAMPLE_RATE} Hz"));
    }
    let source = WORKLET.replace("FRAME", &FRAME_SAMPLES.to_string());
    let blob_options = BlobPropertyBag::new();
    blob_options.set_type("text/javascript");
    let blob =
        Blob::new_with_str_sequence_and_options(&Array::of1(&source.into()), &blob_options).map_err(js_message)?;
    let url = Url::create_object_url_with_blob(&blob).map_err(js_message)?;
    let added = context.audio_worklet().map_err(js_message)?.add_module(&url).map_err(js_message)?;
    let added = JsFuture::from(added).await;
    let _ = Url::revoke_object_url(&url);
    added.map_err(js_message)?;
    let node_options = AudioWorkletNodeOptions::new();
    node_options.set_number_of_inputs(1);
    node_options.set_number_of_outputs(1);
    node_options.set_output_channel_count(&Array::of1(&2.into()));
    let node = AudioWorkletNode::new_with_options(&context, "fireside-io", &node_options).map_err(js_message)?;
    node.connect_with_audio_node(&context.destination()).map_err(js_message)?;
    // Allowed once the page has been interacted with, as joining voice is.
    let _ = context.resume();
    Ok((context, node))
}

/// Asks for the microphone and connects it to the worklet, in place of any that's open.
async fn open_mic(me: Weak<RefCell<Inner>>, cleanup: Cleanup) {
    let stream = microphone(cleanup).await;
    let Some(inner) = me.upgrade() else {
        // The engine is gone, and nothing else would let go of it.
        if let Ok(stream) = stream {
            stop_tracks(&stream);
        }
        return;
    };
    let mut guard = inner.borrow_mut();
    let ends = guard.device.context.as_ref().map(|c| (c.context.clone(), c.node.clone()));
    let mut answer = guard.device.requests.answered(stream.is_ok(), ends.is_some());
    let mut why = String::new();
    match (stream, ends) {
        (Ok(stream), Some((context, node))) if answer == Answer::Connect => match connect(&context, &node, &stream) {
            Ok(source) => {
                let on_ended = on_ended(&me, &stream);
                let delay = delay(&stream);
                let mic = Mic { stream, source, _on_ended: on_ended };
                // Only now that the new one is connected, and before the page lets any sound
                // through, so there's neither a gap nor both at once.
                match guard.device.mic.replace(mic) {
                    Some(old) => {
                        old.close();
                        guard.device.generations.replaced(delay);
                    }
                    None => guard.mic_changed(delay),
                }
                guard.device.requests.opened();
            }
            Err(e) => {
                stop_tracks(&stream);
                why = e;
                answer = guard.device.requests.fail();
            }
        },
        (Ok(stream), _) => stop_tracks(&stream),
        (Err(e), _) => why = e,
    }
    match answer {
        Answer::Connect | Answer::Drop => {}
        Answer::NoChange => guard.error(format!("couldn't change the microphone's processing: {why}")),
        Answer::NoMicrophone => guard.mic_error(format!("couldn't open the microphone: {why}")),
    }
    // It may have been changed again while the browser asked.
    let outputs = guard.reconcile();
    drop(guard);
    inner.borrow().emit(outputs);
}

fn connect(
    context: &AudioContext,
    node: &AudioWorkletNode,
    stream: &MediaStream,
) -> Result<MediaStreamAudioSourceNode, String> {
    let source = context.create_media_stream_source(stream).map_err(js_message)?;
    source.connect_with_audio_node(node).map_err(js_message)?;
    Ok(source)
}

/// How many samples the microphone's sound takes to reach the worklet, as far as the browser says.
fn delay(stream: &MediaStream) -> usize {
    let track = stream.get_audio_tracks().get(0).unchecked_into::<MediaStreamTrack>();
    web_state::delay(Reflect::get(&track.get_settings(), &"latency".into()).ok().and_then(|l| l.as_f64()))
}

/// Watches for the microphone going away by itself.
fn on_ended(me: &Weak<RefCell<Inner>>, stream: &MediaStream) -> Closure<dyn FnMut()> {
    let (me, id) = (me.clone(), stream.id());
    let on_ended = Closure::<dyn FnMut()>::new(move || {
        let Some(inner) = me.upgrade() else { return };
        // Taken out rather than dropped here: it owns the closure that's running.
        let gone = inner.borrow_mut().device.mic.take_if(|mic| mic.stream.id() == id);
        let Some(gone) = gone else { return };
        let mut outputs = Vec::new();
        {
            let mut inner = inner.borrow_mut();
            inner.device.requests.lost();
            inner.mic_changed(0);
            inner.processor.stop(&mut |output| outputs.push(output));
            inner.mic_error("the microphone was disconnected, or the browser took it away".into());
        }
        inner.borrow().emit(outputs);
        wasm_bindgen_futures::spawn_local(async move { gone.close() });
    });
    for track in stream.get_tracks().iter() {
        track.unchecked_into::<MediaStreamTrack>().set_onended(Some(on_ended.as_ref().unchecked_ref()));
    }
    on_ended
}

async fn microphone(cleanup: Cleanup) -> Result<MediaStream, String> {
    let devices = web_sys::window()
        .ok_or("not in a browser window")?
        .navigator()
        .media_devices()
        .map_err(|_| "this page can't use a microphone (it needs HTTPS)".to_owned())?;
    let audio = Object::new();
    for (key, on) in [
        ("echoCancellation", cleanup.echo_cancellation),
        ("noiseSuppression", cleanup.noise_suppression),
        ("autoGainControl", true),
    ] {
        let _ = Reflect::set(&audio, &key.into(), &on.into());
    }
    let _ = Reflect::set(&audio, &"channelCount".into(), &1.into());
    let constraints = MediaStreamConstraints::new();
    constraints.set_audio(&audio);
    let promise = devices.get_user_media_with_constraints(&constraints).map_err(js_message)?;
    let stream = JsFuture::from(promise).await.map_err(|e| {
        let name = Reflect::get(&e, &"name".into()).ok().and_then(|n| n.as_string());
        match name.as_deref() {
            Some("NotAllowedError") => "it's blocked. Allow it for this site in your browser, then try again".into(),
            Some("NotFoundError") => "there isn't one".into(),
            _ => js_message(e),
        }
    })?;
    Ok(stream.unchecked_into())
}

/// A JavaScript exception's message.
fn js_message(e: JsValue) -> String {
    Reflect::get(&e, &"message".into())
        .ok()
        .and_then(|m| m.as_string())
        .or_else(|| e.as_string())
        .unwrap_or_else(|| format!("{e:?}"))
}
