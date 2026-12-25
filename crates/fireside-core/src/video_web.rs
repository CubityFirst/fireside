//! Video in the browser: watching other people's screen shares and cameras. Nothing is sent from
//! here, since the server only takes frames from the app.
//!
//! Frames come as in the app, one stream each (see `conn::web`), and are ordered by the same
//! [`Reorder`]. The browser's own decoder turns them into pictures
//! ([WebCodecs](https://developer.mozilla.org/docs/Web/API/WebCodecs_API)); where it has none, or
//! none for H.264, [`Event::WatchFailed`] says so. It gets AV1 if it says that the graphics card
//! can play it. The sound of a share plays like the app's.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fireside_audio::stream_sound::{StreamSound, StreamSounds, now_us};
use fireside_proto::av1;
use fireside_proto::stream_sound::SoundPacket;
use fireside_proto::video::{Codec, Frame, Limits, VideoStream};
use fireside_proto::{ClientMsg, ServerMsg, SessionId};
use js_sys::{Object, Reflect, Uint8Array, Uint8ClampedArray};
use tokio::sync::mpsc;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::OffscreenCanvas;

pub use crate::watch::{Picture, VideoOutput, WatchStats};

use crate::rt::{self, Instant};
use crate::store::LocalUser;
use crate::voice::local_user;
use crate::watch::{Key, Queue, Reorder, STATS_EVERY};
use crate::{Event, ServerId, Sink};

/// How often gaps and keyframe requests are looked at.
const TICK: Duration = Duration::from_millis(100);
/// Frames waiting to decode before giving up on them and waiting for a keyframe.
const MAX_BACKLOG: usize = 30;
/// While frames are waiting, pictures are only drawn this often, to catch up.
const BUSY_DRAW: Duration = Duration::from_millis(100);

/// Larger pictures aren't drawn: no server allows them, and each takes memory for its size.
const MAX_PIXELS: u64 = 3840 * 2160;

const NO_DECODER: &str = "This browser can't decode video. Try a current Chrome, Edge, Firefox or Safari, or the app.";
const OLD_SERVER: &str = "This server is too old to send video to a browser. Watch in the app instead.";
const NO_H264: &str = "This browser can't play H.264 video. Try Chrome, Edge or Safari, or the app.";

/// Browsers send no video, and decide for themselves how to decode it.
pub const HARDWARE_VIDEO: bool = false;

pub fn set_hardware_encoding(_: bool) {}

pub fn set_hardware_decoding(_: bool) {}

/// Whether the page can show a canvas.
static SHOWS_CANVAS: AtomicBool = AtomicBool::new(false);

/// Whether to hand over pictures as canvases, which stay on the graphics card. Reading them back from
/// there holds up the whole page, voice included, for longer than a frame lasts.
pub fn set_shows_canvas(yes: bool) {
    SHOWS_CANVAS.store(yes, Ordering::Relaxed);
}

#[wasm_bindgen]
extern "C" {
    /// <https://developer.mozilla.org/docs/Web/API/VideoDecoder>. Bound here, like WebTransport,
    /// because web-sys only has WebCodecs behind `--cfg web_sys_unstable_apis`.
    type VideoDecoder;

    #[wasm_bindgen(catch, constructor)]
    fn new(init: &Object) -> Result<VideoDecoder, JsValue>;

    #[wasm_bindgen(catch, static_method_of = VideoDecoder, js_name = isConfigSupported)]
    fn is_config_supported(config: &Object) -> Result<js_sys::Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn configure(this: &VideoDecoder, config: &Object) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    fn decode(this: &VideoDecoder, chunk: &EncodedVideoChunk) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch)]
    fn close(this: &VideoDecoder) -> Result<(), JsValue>;

    #[wasm_bindgen(method, getter)]
    fn state(this: &VideoDecoder) -> String;

    #[wasm_bindgen(method, getter, js_name = decodeQueueSize)]
    fn decode_queue_size(this: &VideoDecoder) -> u32;

    type EncodedVideoChunk;

    #[wasm_bindgen(catch, constructor)]
    fn new(init: &Object) -> Result<EncodedVideoChunk, JsValue>;

    type VideoFrame;

    #[wasm_bindgen(method, getter, js_name = displayWidth)]
    fn display_width(this: &VideoFrame) -> u32;

    #[wasm_bindgen(method, getter, js_name = displayHeight)]
    fn display_height(this: &VideoFrame) -> u32;

    #[wasm_bindgen(method, getter)]
    fn timestamp(this: &VideoFrame) -> f64;

    #[wasm_bindgen(method, js_name = close)]
    fn close_frame(this: &VideoFrame);

    type CanvasContext;

    #[wasm_bindgen(method, catch, js_name = drawImage)]
    fn draw_image(this: &CanvasContext, image: &VideoFrame, x: f64, y: f64) -> Result<(), JsValue>;

    #[wasm_bindgen(method, catch, js_name = getImageData)]
    fn get_image_data(this: &CanvasContext, x: u32, y: u32, width: u32, height: u32) -> Result<ImageData, JsValue>;

    type ImageData;

    #[wasm_bindgen(method, getter)]
    fn data(this: &ImageData) -> Uint8ClampedArray;
}

/// A JavaScript object with these properties.
fn object(properties: &[(&str, JsValue)]) -> Object {
    let object = Object::new();
    for (key, value) in properties {
        // Setting a property of a plain object can't fail.
        let _ = Reflect::set(&object, &(*key).into(), value);
    }
    object
}

/// The streams being watched, on every server.
pub struct Video {
    sink: Sink,
    sounds: StreamSounds,
    servers: RefCell<HashMap<ServerId, ServerVideo>>,
}

struct ServerVideo {
    conn: usize,
    /// Control messages on this connection.
    control: mpsc::UnboundedSender<ClientMsg>,
    limits: Option<Limits>,
    streams: Vec<VideoStream>,
    watching: HashMap<Key, Watch>,
}

/// One stream you're watching.
struct Watch {
    reorder: Reorder,
    player: Player,
    view: Rc<View>,
    /// The server knows that this browser plays AV1.
    said_av1: bool,
    keyframe_requests: u64,
    frames: u64,
    bytes: u64,
    /// Bytes and pictures as of the last report.
    reported: (u64, u64),
}

impl Watch {
    /// Decodes and shows frames, once their sound has caught up.
    fn play(&self, frames: Vec<Frame>) {
        for frame in frames {
            let hold = self.view.sound.as_ref().map_or(Duration::ZERO, |s| s.hold());
            if !self.player.frames.push(frame, Instant::now() + hold) {
                self.view.lost_track.set(true);
            }
        }
    }
}

impl Video {
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new(sink: Sink, sounds: StreamSounds) -> Arc<Self> {
        Arc::new(Self { sink, sounds, servers: RefCell::default() })
    }

    /// Runs `job`: everything here already happens in order, on the page's one thread.
    pub fn in_order(&self, job: impl FnOnce()) {
        job();
    }

    /// A connection was established. Dropping the guard unregisters it.
    pub(crate) fn connected(
        self: &Arc<Self>,
        server: ServerId,
        conn: usize,
        control: mpsc::UnboundedSender<ClientMsg>,
    ) -> VideoGuard {
        let entry = ServerVideo { conn, control, limits: None, streams: Vec::new(), watching: HashMap::new() };
        self.servers.borrow_mut().insert(server, entry);
        let video = self.clone();
        let ticking = rt::spawn(async move {
            let mut ticks = rt::Interval::new(TICK);
            let mut reported = Instant::now();
            loop {
                ticks.tick().await;
                video.tick(server);
                let since = reported.elapsed();
                if since >= STATS_EVERY {
                    reported = Instant::now();
                    video.report(server, since.as_secs_f32());
                }
            }
        });
        VideoGuard { video: self.clone(), server, conn, ticking }
    }

    /// Watches control messages for anything about video.
    pub fn message(&self, server: ServerId, msg: &ServerMsg) {
        let mut servers = self.servers.borrow_mut();
        let Some(s) = servers.get_mut(&server) else { return };
        match msg {
            ServerMsg::VideoLimits(limits) => s.limits = Some(*limits),
            ServerMsg::VideoStreams(list) => {
                s.streams = list.clone();
                // Streams that ended take their players with them.
                s.watching.retain(|key, _| list.iter().any(|st| (st.session, st.stream) == *key));
            }
            _ => {}
        }
    }

    pub fn watch(&self, server: ServerId, key: Key, output: VideoOutput, volume: LocalUser) {
        let mut servers = self.servers.borrow_mut();
        let Some(s) = servers.get_mut(&server) else { return };
        let fail = |reason: &str| {
            let reason = reason.to_owned();
            (self.sink)(Event::WatchFailed { server, session: key.0, stream: key.1, reason });
        };
        if !Reflect::has(&js_sys::global(), &"VideoDecoder".into()).unwrap_or(false) {
            return fail(NO_DECODER);
        }
        if !s.limits.is_some_and(|l| l.browsers) {
            return fail(OLD_SERVER);
        }
        let camera = s.streams.iter().any(|st| (st.session, st.stream) == key && st.source.is_camera());
        let sound = (!camera).then(|| self.sounds.open(local_user(volume)));
        let _ =
            s.control.send(ClientMsg::WatchVideo { session: key.0, stream: key.1, sound: sound.is_some(), av1: false });
        let view = Rc::new(View {
            output,
            sound,
            canvas: RefCell::default(),
            spare: RefCell::default(),
            shown: Cell::new(0),
            size: Cell::default(),
            latency_us: Cell::new(None),
            drawn: Cell::new(None),
            waiting: Cell::new(0),
            lost_track: Cell::new(false),
            unsupported: Cell::new(false),
            av1: Cell::new(false),
            plays_av1: Cell::new(None),
        });
        let player = Player::new(view.clone());
        let reorder = Reorder::new();
        let watch = Watch {
            reorder,
            player,
            view,
            said_av1: false,
            keyframe_requests: 0,
            frames: 0,
            bytes: 0,
            reported: (0, 0),
        };
        s.watching.insert(key, watch);
    }

    pub fn unwatch(&self, server: ServerId, key: Key) {
        let mut servers = self.servers.borrow_mut();
        let Some(s) = servers.get_mut(&server) else { return };
        if s.watching.remove(&key).is_some() {
            let _ = s.control.send(ClientMsg::UnwatchVideo { session: key.0, stream: key.1 });
        }
    }

    /// Your volume for a stream you're watching.
    pub fn set_volume(&self, server: ServerId, key: Key, volume: LocalUser) {
        let servers = self.servers.borrow();
        if let Some(sound) = servers.get(&server).and_then(|s| s.watching.get(&key)?.view.sound.as_ref()) {
            sound.set_volume(local_user(volume));
        }
    }

    /// A packet of a stream's sound arrived. Dropped unless you're watching it.
    pub fn sound(&self, server: ServerId, sender: SessionId, packet: SoundPacket<'_>) {
        let servers = self.servers.borrow();
        let watch = servers.get(&server).and_then(|s| s.watching.get(&(sender, packet.stream)));
        if let Some(sound) = watch.and_then(|w| w.view.sound.as_ref()) {
            sound.push(packet.seq, packet.captured_us, packet.opus);
        }
    }

    /// A relayed frame arrived.
    pub(crate) fn frame(&self, server: ServerId, sender: SessionId, frame: Frame) {
        let key = (sender, frame.header.stream);
        let mut servers = self.servers.borrow_mut();
        let Some(s) = servers.get_mut(&server) else { return };
        let Some(w) = s.watching.get_mut(&key) else { return };
        w.frames += 1;
        w.bytes += frame.payload.len() as u64;
        let ready = w.reorder.push(frame, Instant::now());
        w.play(ready.frames);
        if ready.request_keyframe {
            w.keyframe_requests += 1;
            let _ = s.control.send(ClientMsg::RequestKeyframe { session: key.0, stream: key.1 });
        }
    }

    fn tick(&self, server: ServerId) {
        let now = Instant::now();
        let mut servers = self.servers.borrow_mut();
        let Some(s) = servers.get_mut(&server) else { return };
        // No use receiving what can't be played.
        for ((session, stream), _) in s.watching.extract_if(|_, w| w.view.unsupported.get()) {
            let _ = s.control.send(ClientMsg::UnwatchVideo { session, stream });
            (self.sink)(Event::WatchFailed { server, session, stream, reason: NO_H264.to_owned() });
        }
        for (&(session, stream), w) in &mut s.watching {
            let offered = s.streams.iter().any(|st| (st.session, st.stream) == (session, stream) && st.av1);
            if offered && w.view.plays_av1.get().is_none() {
                w.view.plays_av1.set(Some(false));
                let view = w.view.clone();
                // Goes on by itself.
                let _ = rt::spawn(async move {
                    // On the processor it takes more work than H.264, which there's always.
                    let config = decoder_config(AV1);
                    let _ = Reflect::set(&config, &"hardwareAcceleration".into(), &"prefer-hardware".into());
                    if supported(&config).await {
                        view.plays_av1.set(Some(true));
                    }
                });
            }
            let av1 = offered && w.view.plays_av1.get() == Some(true);
            if std::mem::replace(&mut w.said_av1, av1) != av1 {
                let sound = w.view.sound.is_some();
                let _ = s.control.send(ClientMsg::WatchVideo { session, stream, sound, av1 });
            }
            let request = if w.view.lost_track.take() { w.reorder.decoder_failed(now) } else { w.reorder.tick(now) };
            if request {
                w.keyframe_requests += 1;
                let _ = s.control.send(ClientMsg::RequestKeyframe { session, stream });
            }
        }
    }

    fn report(&self, server: ServerId, secs: f32) {
        let mut events = Vec::new();
        if let Some(s) = self.servers.borrow_mut().get_mut(&server) {
            for (&(session, stream), w) in &mut s.watching {
                let shown = w.view.shown.get();
                let (bytes_before, shown_before) = std::mem::replace(&mut w.reported, (w.bytes, shown));
                let (width, height) = w.view.size.get();
                let stats = WatchStats {
                    width,
                    height,
                    fps: (shown - shown_before) as f32 / secs,
                    bitrate: ((w.bytes - bytes_before) as f32 * 8.0 / secs) as u32,
                    latency_ms: w.view.latency_us.get().map(|us| us as f32 / 1000.0),
                    frames: w.frames,
                    keyframe_requests: w.keyframe_requests,
                    av1: w.view.av1.get(),
                    hardware: false,
                    sound: w.view.sound.as_ref().map(|s| s.stats()),
                };
                events.push(Event::WatchStats { server, session, stream, stats });
            }
        }
        for event in events {
            (self.sink)(event);
        }
    }
}

/// Unregisters a connection when dropped.
pub(crate) struct VideoGuard {
    video: Arc<Video>,
    server: ServerId,
    conn: usize,
    ticking: rt::Task,
}

impl Drop for VideoGuard {
    fn drop(&mut self) {
        self.ticking.abort();
        let mut servers = self.video.servers.borrow_mut();
        // Unless it has been replaced already.
        if servers.get(&self.server).is_some_and(|s| s.conn == self.conn) {
            servers.remove(&self.server);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Showing

/// Where a stream's pictures go, and how it's doing.
struct View {
    output: VideoOutput,
    /// Waits for the pictures.
    sound: Option<StreamSound>,
    /// Turns the decoder's pictures into ones to show.
    canvas: RefCell<Option<Canvas>>,
    /// A spent buffer.
    spare: RefCell<Vec<u8>>,
    shown: Cell<u64>,
    size: Cell<(u32, u32)>,
    /// Latest capture-to-screen delay.
    latency_us: Cell<Option<u64>>,
    drawn: Cell<Option<Instant>>,
    /// Frames the decoder still has to do.
    waiting: Cell<u32>,
    /// It needs a keyframe; handled on the next tick.
    lost_track: Cell<bool>,
    /// The browser has no decoder for this; the next tick stops watching.
    unsupported: Cell<bool>,
    /// The last frame was AV1.
    av1: Cell<bool>,
    /// Whether the browser plays AV1, once it has been asked.
    plays_av1: Cell<Option<bool>>,
}

struct Canvas {
    canvas: OffscreenCanvas,
    context: CanvasContext,
    size: (u32, u32),
    /// Its pictures are read back, so they're better off outside the graphics card.
    read: bool,
}

impl View {
    fn show(&self, frame: &VideoFrame) {
        let captured_us = frame.timestamp() as u64;
        // Too slow to draw them all: only some, until it has caught up.
        let busy = self.waiting.get() > 1 && self.drawn.get().is_some_and(|t| t.elapsed() < BUSY_DRAW);
        if busy {
            return;
        }
        self.drawn.set(Some(Instant::now()));
        let (width, height) = (frame.display_width(), frame.display_height());
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return;
        }
        let picture = match self.draw(frame, width, height) {
            Ok(picture) => picture,
            Err(e) => return tracing::debug!("couldn't draw a picture: {e:?}"),
        };
        self.shown.set(self.shown.get() + 1);
        self.size.set((width, height));
        if captured_us > 0 {
            self.latency_us.set(u64::try_from(now_us() - captured_us as i64).ok());
            if let Some(sound) = &self.sound {
                sound.picture_shown(captured_us);
            }
        }
        let spent = (self.output.0)(picture);
        self.spare.replace(spent.unwrap_or_default());
    }

    /// Not every browser can show a `VideoFrame` itself with WebGPU, but all can show a canvas.
    fn draw(&self, frame: &VideoFrame, width: u32, height: u32) -> Result<Picture, JsValue> {
        let read = !SHOWS_CANVAS.load(Ordering::Relaxed);
        let mut canvas = self.canvas.borrow_mut();
        if canvas.as_ref().is_none_or(|c| (c.size, c.read) != ((width, height), read)) {
            let new = OffscreenCanvas::new(width, height)?;
            let options = object(&[("willReadFrequently", read.into()), ("alpha", false.into())]);
            let context = new.get_context_with_context_options("2d", &options)?.ok_or("no 2D canvas")?;
            *canvas = Some(Canvas { canvas: new, context: context.unchecked_into(), size: (width, height), read });
        }
        let Canvas { canvas, context, .. } = canvas.as_ref().expect("made above");
        context.draw_image(frame, 0.0, 0.0)?;
        if !read {
            return Ok(Picture::Canvas(canvas.clone()));
        }
        let data = context.get_image_data(0, 0, width, height)?.data();
        let mut rgba = self.spare.take();
        rgba.resize(data.length() as usize, 0);
        data.copy_to(&mut rgba);
        Ok(Picture::Rgba { width, height, rgba })
    }
}

// ---------------------------------------------------------------------------------------------
// Decoding

/// Decodes one stream. Dropping it stops.
struct Player {
    frames: Queue,
    task: rt::Task,
}

impl Player {
    fn new(view: Rc<View>) -> Self {
        let (frames, rx) = Queue::new(MAX_BACKLOG);
        let task = rt::spawn(async move {
            if let Err(Unsupported) = play(rx, view.clone()).await {
                view.unsupported.set(true);
            }
        });
        Self { frames, task }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The browser has no decoder for this.
struct Unsupported;

/// What a 1080p60 share in AV1 is called, to ask whether the browser could play it.
const AV1: &str = "av01.0.09M.08";

fn decoder_config(codec: &str) -> Object {
    object(&[("codec", codec.into()), ("optimizeForLatency", true.into())])
}

async fn supported(config: &Object) -> bool {
    let answer = match VideoDecoder::is_config_supported(config) {
        Ok(answer) => JsFuture::from(answer).await,
        Err(e) => Err(e),
    };
    answer.and_then(|answer| Reflect::get(&answer, &"supported".into())).is_ok_and(|s| s.is_truthy())
}

async fn play(mut frames: mpsc::Receiver<(Frame, Instant)>, view: Rc<View>) -> Result<(), Unsupported> {
    let mut decoder: Option<Decoder> = None;
    while let Some((frame, due)) = frames.recv().await {
        let now = Instant::now();
        if due > now {
            rt::sleep(due - now).await;
        }
        // Nothing decodes until a keyframe arrives, at first and after a mistake.
        decoder = decoder.filter(|d| d.decoder.state() == "configured");
        let av1 = frame.header.codec == Codec::Av1;
        view.av1.set(av1);
        let name = if av1 { av1::codec_name } else { codec };
        if frame.header.keyframe
            && let Some(codec) = name(&frame.payload)
            && decoder.as_ref().is_none_or(|d| d.codec != codec)
        {
            decoder = match Decoder::new(codec, &view).await {
                // It said it could. There's still H.264.
                Err(Unsupported) if av1 => {
                    view.plays_av1.set(Some(false));
                    None
                }
                made => made?,
            };
        }
        let Some(running) = &decoder else { continue };
        let waiting = running.decoder.decode_queue_size();
        view.waiting.set(waiting);
        if waiting as usize > MAX_BACKLOG || running.decode(&frame).is_err() {
            decoder = None;
            view.lost_track.set(true);
        }
    }
    Ok(())
}

struct Decoder {
    decoder: VideoDecoder,
    codec: String,
    /// Called by `decoder` for as long as it's open.
    _on_frame: Closure<dyn FnMut(VideoFrame)>,
    _on_error: Closure<dyn FnMut(JsValue)>,
}

impl Decoder {
    /// `Ok(None)` if it couldn't be set up just now.
    async fn new(codec: String, view: &Rc<View>) -> Result<Option<Self>, Unsupported> {
        let config = decoder_config(&codec);
        if !supported(&config).await {
            return Err(Unsupported);
        }
        let shown = view.clone();
        let on_frame = Closure::<dyn FnMut(VideoFrame)>::new(move |frame: VideoFrame| {
            shown.show(&frame);
            // The decoder only has a few of these: left open, it would stop.
            frame.close_frame();
        });
        let view = view.clone();
        let on_error = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| {
            tracing::debug!("the video decoder gave up: {e:?}");
            view.lost_track.set(true);
            if view.av1.get() {
                view.plays_av1.set(Some(false));
            }
        });
        let init = object(&[("output", on_frame.as_ref().clone()), ("error", on_error.as_ref().clone())]);
        let decoder = match VideoDecoder::new(&init) {
            Ok(decoder) => decoder,
            Err(e) => {
                tracing::debug!("no video decoder: {e:?}");
                return Ok(None);
            }
        };
        let this = Self { decoder, codec, _on_frame: on_frame, _on_error: on_error };
        Ok(this.decoder.configure(&config).is_ok().then_some(this))
    }

    fn decode(&self, frame: &Frame) -> Result<(), JsValue> {
        let kind = if frame.header.keyframe { "key" } else { "delta" };
        self.decoder.decode(&EncodedVideoChunk::new(&object(&[
            ("type", kind.into()),
            ("timestamp", (frame.header.captured_us as f64).into()),
            ("data", Uint8Array::from(&frame.payload[..]).into()),
        ]))?)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Fails if it closed itself after an error.
        let _ = self.decoder.close();
    }
}

/// The WebCodecs name of a keyframe's H.264 profile and level, from its sequence parameter set.
/// Frames are Annex B: units behind start codes.
fn codec(keyframe: &[u8]) -> Option<String> {
    let start = |unit: &[u8]| unit[..3] == [0, 0, 1] && unit[3] & 0x1f == 7;
    let sps = keyframe.windows(7).find(|unit| start(unit))?;
    Some(format!("avc1.{:02x}{:02x}{:02x}", sps[4], sps[5], sps[6]))
}
