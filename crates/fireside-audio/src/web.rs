//! The engine in a browser: Web Audio in place of cpal. An `AudioWorklet` hands the page the
//! microphone 20 ms at a time and plays back the mix the page hands it, and those ticks are the
//! engine's clock. Capture, Opus and the mixer run on the page, the same code as on desktops.
//!
//! The browser's own echo cancellation, noise suppression and gain control clean up the
//! microphone first. It always uses the default devices: browsers pick them, and ask permission
//! for the microphone the first time it opens.
//!
//! Everything runs on the page's one thread, so the state is an `Rc<RefCell<_>>`.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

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

use crate::capture::{Controls, Output, Processor};
use crate::cues::{self, Cue};
use crate::mixer::{Mixer, TICK_LEN};
use crate::{AudioEvent, AudioSettings, FRAME_SAMPLES, LocalUser, SAMPLE_RATE, Source, TransmitMode};

/// Mixed ticks the worklet should hold: enough to ride out a busy page without adding much delay.
const TARGET_BUFFERED: u64 = 3;
/// Ticks the speakers stay on after a chime, covering output latency.
const CUE_TAIL_TICKS: usize = 20;

/// The worklet: collects the microphone into 20 ms frames for the page, and plays the stereo
/// ticks the page sends. A frame comes back as `null` when no microphone is connected.
const WORKLET: &str = r#"
class FiresideIo extends AudioWorkletProcessor {
  constructor() {
    super();
    this.frame = new Float32Array(FRAME);
    this.filled = 0;
    this.heard = false;
    this.queue = [];
    this.head = null;
    this.at = 0;
    this.finished = 0;
    this.port.onmessage = (e) => {
      if (e.data === "clear") {
        this.finished += this.queue.length + (this.head ? 1 : 0);
        this.queue = [];
        this.head = null;
      } else {
        this.queue.push(e.data);
      }
    };
  }
  process(inputs, outputs) {
    const input = inputs[0] && inputs[0][0];
    const left = outputs[0][0];
    const right = outputs[0][1] || left;
    if (input) this.heard = true;
    for (let i = 0; i < left.length; i++) {
      this.frame[this.filled++] = input ? input[i] : 0;
      if (this.filled === FRAME) {
        const finished = this.finished;
        if (this.heard) {
          this.port.postMessage({ input: this.frame, finished }, [this.frame.buffer]);
          this.frame = new Float32Array(FRAME);
        } else {
          this.port.postMessage({ input: null, finished });
        }
        this.filled = 0;
        this.heard = !!input;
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
    device: Device,
    /// To hand the async setup a way back.
    me: Weak<RefCell<Inner>>,
}

#[derive(Default)]
struct Device {
    context: Option<Context>,
    /// The context is being set up.
    starting: bool,
    /// Setting up the context failed. Not tried again until it's no longer wanted.
    failed: bool,
    mic: Option<(MediaStream, MediaStreamAudioSourceNode)>,
    /// The microphone is being asked for.
    mic_starting: bool,
    /// The microphone was refused or failed. Not asked for again until it's no longer wanted.
    mic_failed: bool,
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
        let inner = Rc::new_cyclic(|me| {
            RefCell::new(Inner {
                controls,
                playback: false,
                mixer: Mixer::with_volume(settings.output_volume),
                processor: Processor::new(VoiceSettings::default(), settings.vad_threshold_db),
                events: Rc::new(events),
                outgoing: Rc::new(outgoing),
                cue_ticks: 0,
                device: Device::default(),
                me: me.clone(),
            })
        });
        Self { inner }
    }

    /// Runs `f`, then opens or closes the devices to match.
    fn update(&self, f: impl FnOnce(&mut Inner)) {
        let outputs = {
            let mut inner = self.inner.borrow_mut();
            f(&mut inner);
            inner.reconcile()
        };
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
        let mut outputs = Vec::new();
        self.update(|i| {
            if i.controls.transmit && !allowed {
                i.processor.end(&mut |output| outputs.push(output));
            }
            i.controls.transmit = allowed;
        });
        self.inner.borrow().emit(outputs);
    }

    /// Reports [`AudioEvent::InputLevel`] while on, opening the microphone if needed.
    pub fn set_monitor(&self, on: bool) {
        self.update(|i| i.controls.monitor = on);
    }

    /// Whether received voice is played (in a voice channel and not deafened).
    pub fn set_playback(&self, on: bool) {
        self.update(|i| {
            if i.playback && !on {
                i.mixer.clear_audio();
                i.clear_worklet();
            }
            i.playback = on;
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
    pub fn set_devices(&self, _input: Option<String>, _output: Option<String>) {}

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

/// Device names in the browser: none, it picks them.
pub fn list_devices() -> (Vec<String>, Vec<String>) {
    (Vec::new(), Vec::new())
}

impl Inner {
    fn wants_input(&self) -> bool {
        self.controls.transmit || self.controls.monitor
    }

    fn wants_context(&self) -> bool {
        self.wants_input() || self.playback || self.cue_ticks > 0
    }

    fn emit(&self, outputs: Vec<Output>) {
        for output in outputs {
            match output {
                Output::Datagram(datagram) => (self.outgoing)(datagram),
                Output::Speaking(on) => (self.events)(AudioEvent::LocalSpeaking(on)),
                Output::Level(db) => (self.events)(AudioEvent::InputLevel(db)),
            }
        }
    }

    fn error(&self, message: String) {
        tracing::warn!("audio: {message}");
        (self.events)(AudioEvent::Error(message));
    }

    /// Opens or closes the context and microphone to match what's wanted. Returns what closing
    /// the microphone produced (the end of a talk burst).
    fn reconcile(&mut self) -> Vec<Output> {
        let mut outputs = Vec::new();
        if !self.wants_input() {
            self.device.mic_failed = false;
            if self.close_mic() {
                self.processor.stop(&mut |output| outputs.push(output));
            }
        }
        // Only worklet ticks count a chime down, so with audio failed one would keep it wanted
        // (and the failure latched) for good.
        if self.device.failed && self.cue_ticks > 0 {
            self.cue_ticks = 0;
            self.mixer.clear_cues();
        }
        if !self.wants_context() {
            self.device.failed = false;
            self.close_context();
            return outputs;
        }
        match &self.device.context {
            None if !self.device.starting && !self.device.failed => {
                self.device.starting = true;
                wasm_bindgen_futures::spawn_local(open_context(self.me.clone()));
            }
            Some(context) => {
                // Browsers start a context suspended until the page has been interacted with.
                if context.context.state() == AudioContextState::Suspended {
                    let _ = context.context.resume();
                }
                if self.wants_input()
                    && self.device.mic.is_none()
                    && !self.device.mic_starting
                    && !self.device.mic_failed
                {
                    self.device.mic_starting = true;
                    wasm_bindgen_futures::spawn_local(open_mic(self.me.clone()));
                }
            }
            None => {}
        }
        outputs
    }

    /// Returns whether a microphone was open.
    fn close_mic(&mut self) -> bool {
        let Some((stream, source)) = self.device.mic.take() else { return false };
        let _ = source.disconnect();
        for track in stream.get_tracks().iter() {
            track.unchecked_into::<MediaStreamTrack>().stop();
        }
        true
    }

    fn close_context(&mut self) {
        if let Some(context) = self.device.context.take() {
            context.node.port().map(|port| port.set_onmessage(None)).ok();
            let _ = context.context.close();
        }
    }

    fn clear_worklet(&self) {
        if let Some(context) = &self.device.context
            && let Ok(port) = context.node.port()
        {
            let _ = port.post_message(&"clear".into());
        }
    }

    /// One 20 ms tick from the worklet: `input` is the microphone, if one is connected, and
    /// `finished` how many mixed ticks it had played or cleared when it sent this.
    fn tick(&mut self, input: Option<Vec<f32>>, finished: u64) -> Vec<Output> {
        let mut outputs = Vec::new();
        if let Some(samples) = input
            && self.device.mic.is_some()
            && self.wants_input()
        {
            let controls = self.controls;
            self.processor.push(SAMPLE_RATE, 1, &samples, &controls, &mut |output| outputs.push(output));
        }
        if self.playback || self.cue_ticks > 0 {
            // Keep a few ticks queued in the worklet. A message that waited while the page was
            // busy undercounts what has played, so it can only hold back a tick, never pile
            // up delay.
            let sent = self.device.context.as_ref().map_or(0, |c| c.sent);
            for _ in 0..TARGET_BUFFERED.saturating_sub(sent.saturating_sub(finished)) {
                let mut tick = vec![0.0f32; TICK_LEN];
                self.mixer.render(&mut tick);
                self.send_tick(&tick);
            }
        }
        if self.cue_ticks > 0 {
            self.cue_ticks -= 1;
            if self.cue_ticks == 0 && !self.playback {
                self.mixer.clear_cues();
            }
        }
        outputs.extend(self.reconcile());
        outputs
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
    let Some(inner) = me.upgrade() else { return };
    let mut guard = inner.borrow_mut();
    guard.device.starting = false;
    match opened {
        Ok((context, node)) => {
            let on_tick = {
                let me = me.clone();
                Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
                    let Some(inner) = me.upgrade() else { return };
                    let data = event.data();
                    let finished = Reflect::get(&data, &"finished".into()).ok().and_then(|b| b.as_f64()).unwrap_or(0.0);
                    let input = Reflect::get(&data, &"input".into())
                        .ok()
                        .and_then(|i| i.dyn_into::<Float32Array>().ok())
                        .map(|i| i.to_vec());
                    let outputs = inner.borrow_mut().tick(input, finished as u64);
                    inner.borrow().emit(outputs);
                })
            };
            if let Ok(port) = node.port() {
                port.set_onmessage(Some(on_tick.as_ref().unchecked_ref()));
            }
            guard.device.context = Some(Context { context, node, sent: 0, _on_tick: on_tick });
        }
        Err(e) => {
            guard.device.failed = true;
            guard.error(format!("couldn't start audio: {e}"));
        }
    }
    let outputs = guard.reconcile();
    drop(guard);
    inner.borrow().emit(outputs);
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

/// Asks for the microphone and connects it to the worklet.
async fn open_mic(me: Weak<RefCell<Inner>>) {
    let stream = microphone().await;
    let Some(inner) = me.upgrade() else { return };
    let mut guard = inner.borrow_mut();
    guard.device.mic_starting = false;
    let stream = match stream {
        Ok(stream) => stream,
        Err(e) => {
            guard.device.mic_failed = true;
            guard.error(format!("couldn't open the microphone: {e}"));
            return;
        }
    };
    let connected = match &guard.device.context {
        Some(context) if guard.wants_input() => context
            .context
            .create_media_stream_source(&stream)
            .and_then(|source| source.connect_with_audio_node(&context.node).map(|_| source))
            .map_err(js_message),
        // No longer wanted, or the context closed while the browser asked.
        _ => Err(String::new()),
    };
    match connected {
        Ok(source) => guard.device.mic = Some((stream, source)),
        Err(e) => {
            for track in stream.get_tracks().iter() {
                track.unchecked_into::<MediaStreamTrack>().stop();
            }
            if !e.is_empty() {
                guard.device.mic_failed = true;
                guard.error(format!("couldn't open the microphone: {e}"));
            }
        }
    }
}

async fn microphone() -> Result<MediaStream, String> {
    let devices = web_sys::window()
        .ok_or("not in a browser window")?
        .navigator()
        .media_devices()
        .map_err(|_| "this page can't use a microphone (it needs HTTPS)".to_owned())?;
    let audio = Object::new();
    for key in ["echoCancellation", "noiseSuppression", "autoGainControl"] {
        let _ = Reflect::set(&audio, &key.into(), &true.into());
    }
    let _ = Reflect::set(&audio, &"channelCount".into(), &1.into());
    let constraints = MediaStreamConstraints::new();
    constraints.set_audio(&audio);
    let promise = devices.get_user_media_with_constraints(&constraints).map_err(js_message)?;
    let stream = JsFuture::from(promise).await.map_err(js_message)?;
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
