//! Captures the sound of an application whose window is being shared, for the people watching.
//!
//! - **Windows 10 version 2004 and later:** WASAPI process loopback, which hands over what one
//!   program and the programs it started play, and nothing else (see [`windows`]).
//! - **Elsewhere:** not supported; [`supported`] says why.
//!
//! What's captured never includes Fireside itself, or viewers would hear themselves: a program
//! that Fireside was started from is refused, and checked again while its sound is on.
//!
//! There's no way to choose a whole screen's sound: that would be everything playing on the
//! computer, other calls and private windows included.
//!
//! Capture has a thread of its own, which also encodes. While the application is silent, nothing
//! is sent. While nobody could hear it, nothing is captured or encoded either: the thread only
//! watches for the application closing or starting Fireside.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::codec::Encoder;
use crate::mixer::TICK_LEN;
use crate::{FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

#[cfg(not(windows))]
mod unsupported;
#[cfg(not(windows))]
use self::unsupported as platform;

/// Quieter than the last bit of 16-bit audio: nothing is playing.
const SILENCE: f32 = 2e-5;
/// Frames of silence before sending stops.
const QUIET_FRAMES: u32 = 10;
/// How often to ask again whether anyone could hear it, while nobody can.
const ASK_AGAIN: Duration = Duration::from_millis(20);
/// How often to look for Fireside among the programs the application started.
const RECHECK: Duration = Duration::from_secs(2);
/// Level of [`AppSoundSource::Tone`] (-26 dBFS).
const TONE_LEVEL: f32 = 0.05;

/// What to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppSoundSource {
    /// The application a window belongs to, by its handle.
    Window(usize),
    /// A generated 440 Hz tone, for tests and demos. Works everywhere.
    Tone,
}

/// How a capture is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppSoundState {
    Starting,
    /// Ready, but nothing is captured: nobody could hear it now.
    Waiting,
    /// Capturing. `quiet` while the application plays nothing.
    On {
        quiet: bool,
    },
    /// It ended, and why.
    Failed(String),
}

/// Whether this computer can capture an application's sound, or why not.
pub fn supported() -> Result<(), &'static str> {
    platform::supported()
}

/// Whether the sound of the application behind `window` can be shared right now, or why not.
pub fn check(window: usize) -> Result<(), String> {
    supported()?;
    platform::check(window)
}

/// A running capture. Dropping it ends it before returning.
pub struct AppSound {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<AppSoundState>>,
    thread: Option<JoinHandle<()>>,
}

impl AppSound {
    /// Captures whenever `wanted` says someone could hear it. `send` gets each packet on the capture thread: its sequence number, when
    /// its first sample was captured (microseconds since the Unix epoch) and its Opus payload,
    /// empty when the application has gone quiet.
    pub fn start(
        source: AppSoundSource,
        bitrate: u32,
        wanted: impl Fn() -> bool + Send + 'static,
        send: impl FnMut(u16, u64, &[u8]) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(AppSoundState::Starting));
        let thread = std::thread::Builder::new().name("fireside-app-sound".into()).spawn({
            let (stop, state) = (stop.clone(), state.clone());
            move || {
                let mut pipe = Pipe::new(bitrate, state.clone(), Box::new(wanted), Box::new(send));
                let ended = match source {
                    AppSoundSource::Tone => tone(&stop, &mut pipe),
                    AppSoundSource::Window(window) => platform::capture(window, &stop, &mut pipe),
                };
                pipe.end();
                if let Err(why) = ended {
                    tracing::warn!("application sound: {why}");
                    *state.lock().unwrap() = AppSoundState::Failed(why);
                }
            }
        });
        let thread = thread.inspect_err(|e| *state.lock().unwrap() = AppSoundState::Failed(e.to_string())).ok();
        Self { stop, state, thread }
    }

    pub fn state(&self) -> AppSoundState {
        self.state.lock().unwrap().clone()
    }
}

impl Drop for AppSound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn tone(stop: &AtomicBool, pipe: &mut Pipe) -> Result<(), String> {
    while pipe.wait(stop, || Ok(()))? {
        play_tone(stop, pipe);
    }
    Ok(())
}

fn play_tone(stop: &AtomicBool, pipe: &mut Pipe) {
    let started = Instant::now();
    let from = crate::stream_sound::now_us();
    let mut frame = [0.0f32; TICK_LEN];
    for n in 0u64.. {
        for (i, s) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let t = ((n * FRAME_SAMPLES as u64 + i as u64) % u64::from(SAMPLE_RATE)) as f32 / SAMPLE_RATE as f32;
            *s = [TONE_LEVEL * (std::f32::consts::TAU * 440.0 * t).sin(); 2];
        }
        let end = Duration::from_millis((n + 1) * u64::from(FRAME_MS));
        std::thread::sleep(end.saturating_sub(started.elapsed()));
        if stop.load(Ordering::Relaxed) || !pipe.wanted() {
            break;
        }
        pipe.push(&frame, from + (end.as_micros() as i64 - i64::from(FRAME_MS) * 1000));
    }
}

type Send_ = Box<dyn FnMut(u16, u64, &[u8]) + Send>;
type Wanted = Box<dyn Fn() -> bool + Send>;

/// Cuts captured sound into packets and sends them, unless it's silent.
struct Pipe {
    encoder: Encoder,
    /// Interleaved stereo waiting to fill a packet, and when its first sample was captured.
    pending: Vec<f32>,
    since: i64,
    /// Silent frames in a row.
    quiet: u32,
    sending: bool,
    seq: u16,
    state: Arc<Mutex<AppSoundState>>,
    wanted: Wanted,
    send: Send_,
}

impl Pipe {
    fn new(bitrate: u32, state: Arc<Mutex<AppSoundState>>, wanted: Wanted, send: Send_) -> Self {
        let encoder = Encoder::stereo(bitrate);
        let pending = Vec::with_capacity(TICK_LEN * 4);
        Self { encoder, pending, since: 0, quiet: 0, sending: false, seq: 0, state, wanted, send }
    }

    /// Whether anyone could hear it now.
    fn wanted(&self) -> bool {
        (self.wanted)()
    }

    /// Returns once someone could hear it, or false if told to stop. Capture must be closed. `check`
    /// is whether the source may still be captured, and runs every [`RECHECK`] and before returning.
    fn wait(&mut self, stop: &AtomicBool, check: impl Fn() -> Result<(), String>) -> Result<bool, String> {
        if !self.wanted() {
            self.end();
            // Whoever comes next hears nothing from before they came.
            self.pending.clear();
            self.quiet = 0;
            self.encoder = Encoder::stereo(self.encoder.settings().bitrate);
            *self.state.lock().unwrap() = AppSoundState::Waiting;
            let mut checked = Instant::now();
            while !stop.load(Ordering::Relaxed) && !self.wanted() {
                std::thread::sleep(ASK_AGAIN);
                if checked.elapsed() >= RECHECK {
                    check()?;
                    checked = Instant::now();
                }
            }
            if !stop.load(Ordering::Relaxed) {
                check()?;
                *self.state.lock().unwrap() = AppSoundState::Starting;
            }
        }
        Ok(!stop.load(Ordering::Relaxed))
    }

    /// Capture is running (again).
    #[cfg_attr(not(windows), allow(dead_code))]
    fn running(&self) {
        *self.state.lock().unwrap() = AppSoundState::On { quiet: !self.sending };
    }

    /// Capture was interrupted, and is being started again.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn interrupted(&mut self) {
        self.end();
        *self.state.lock().unwrap() = AppSoundState::Starting;
    }

    /// Interleaved stereo, whose first sample was captured at `captured`.
    fn push(&mut self, samples: &[f32], captured: i64) {
        let due = self.since + (self.pending.len() / 2) as i64 * 1000 / 48;
        let off = captured - due;
        if off.abs() > i64::from(FRAME_MS) * 1000 {
            // There was a break: what's left from before it doesn't belong with this.
            self.pending.clear();
            self.since = captured;
        } else {
            // The capture clock wanders a little.
            self.since += off / 16;
        }
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= TICK_LEN {
            self.frame();
            self.pending.drain(..TICK_LEN);
            self.since += i64::from(FRAME_MS) * 1000;
        }
    }

    /// Sends the first frame of `pending`.
    fn frame(&mut self) {
        let frame = &self.pending[..TICK_LEN];
        if frame.iter().all(|s| s.abs() < SILENCE) {
            self.quiet += 1;
            if self.quiet > QUIET_FRAMES {
                self.end();
            }
        } else {
            self.quiet = 0;
            if !self.sending {
                self.sending = true;
                *self.state.lock().unwrap() = AppSoundState::On { quiet: false };
            }
        }
        if self.sending {
            let (seq, since, send) = (&mut self.seq, self.since, &mut self.send);
            self.encoder.encode(&self.pending[..TICK_LEN], 2, |opus| {
                send(*seq, since as u64, opus);
                *seq = seq.wrapping_add(1);
            });
        }
    }

    /// Says that nothing more is coming for now, if anything was.
    fn end(&mut self) {
        if std::mem::take(&mut self.sending) {
            (self.send)(self.seq, self.since as u64, &[]);
            self.seq = self.seq.wrapping_add(1);
            *self.state.lock().unwrap() = AppSoundState::On { quiet: true };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Sent = Arc<Mutex<Vec<(u16, u64, usize)>>>;

    fn pipe() -> (Pipe, Sent, Arc<Mutex<AppSoundState>>) {
        let sent = Sent::default();
        let state = Arc::new(Mutex::new(AppSoundState::Starting));
        let send = {
            let sent = sent.clone();
            Box::new(move |seq, at, opus: &[u8]| sent.lock().unwrap().push((seq, at, opus.len())))
        };
        (Pipe::new(128_000, state.clone(), Box::new(|| true), send), sent, state)
    }

    fn loud(samples: usize) -> Vec<f32> {
        (0..samples * 2).map(|i| 0.1 * (i as f32 * 0.05).sin()).collect()
    }

    #[test]
    fn packets_are_20_ms_and_say_when_they_were_captured() {
        let (mut pipe, sent, _) = pipe();
        // 10 ms at a time, as WASAPI hands it over, starting half way through a packet's worth.
        for i in 0..10 {
            pipe.push(&loud(480), 1_000_000 + i * 10_000);
        }
        let got = sent.lock().unwrap().clone();
        assert_eq!(
            got.iter().map(|p| (p.0, p.1)).collect::<Vec<_>>(),
            (0..5).map(|i| (i as u16, 1_000_000 + i * 20_000)).collect::<Vec<_>>()
        );
        assert!(got.iter().all(|p| (50..=1000).contains(&p.2)), "{got:?}");
    }

    #[test]
    fn nothing_is_sent_while_the_application_is_silent() {
        let (mut pipe, sent, state) = pipe();
        let mut at = 5_000_000;
        let mut push = |pipe: &mut Pipe, samples: &[f32]| {
            pipe.push(samples, at);
            at += 20_000;
        };
        for _ in 0..50 {
            push(&mut pipe, &[0.0; TICK_LEN]);
        }
        assert!(sent.lock().unwrap().is_empty());
        push(&mut pipe, &loud(960));
        assert_eq!(*state.lock().unwrap(), AppSoundState::On { quiet: false });
        for _ in 0..50 {
            push(&mut pipe, &[0.0; TICK_LEN]);
        }
        // The sound, a moment of the silence after it, and word that it went quiet.
        let got = std::mem::take(&mut *sent.lock().unwrap());
        assert_eq!(got.len(), 1 + QUIET_FRAMES as usize + 1);
        assert_eq!(got.iter().filter(|p| p.2 == 0).count(), 1);
        assert_eq!(got.last().unwrap().2, 0);
        assert_eq!(*state.lock().unwrap(), AppSoundState::On { quiet: true });
        // It starts again on the first frame with anything in it, with no gap in the numbering.
        push(&mut pipe, &loud(960));
        assert_eq!(sent.lock().unwrap()[0].0, got.last().unwrap().0 + 1);
    }

    #[test]
    fn a_break_in_capture_moves_the_time_along() {
        let (mut pipe, sent, _) = pipe();
        pipe.push(&loud(1440), 1_000_000);
        pipe.push(&loud(960), 3_000_000);
        let times: Vec<u64> = sent.lock().unwrap().iter().map(|p| p.1).collect();
        assert_eq!(times, [1_000_000, 3_000_000]);
    }

    #[test]
    fn a_dropped_capture_has_stopped() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sound = AppSound::start(
            AppSoundSource::Tone,
            128_000,
            || true,
            move |seq, at, opus| {
                let _ = tx.send((seq, at, opus.len()));
            },
        );
        let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(first.0 == 0 && first.2 > 0);
        assert_eq!(sound.state(), AppSoundState::On { quiet: false });
        drop(sound);
        // It said goodbye, and its thread (which held the only sender) is gone.
        assert_eq!(rx.iter().last().unwrap().2, 0);
    }

    #[test]
    fn nothing_is_captured_until_someone_could_hear_it() {
        let wanted = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let sound = {
            let wanted = wanted.clone();
            let wanted = move || wanted.load(Ordering::Relaxed);
            AppSound::start(AppSoundSource::Tone, 128_000, wanted, move |seq, at, opus| {
                let _ = tx.send((seq, at, opus.to_vec()));
            })
        };
        let long = Duration::from_secs(10);
        let settle = |state| {
            let until = Instant::now() + long;
            while sound.state() != state {
                assert!(Instant::now() < until, "still {:?}, not {state:?}", sound.state());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        settle(AppSoundState::Waiting);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        let mut first = Vec::new();
        for _ in 0..2 {
            let came = crate::stream_sound::now_us() as u64;
            wanted.store(true, Ordering::Relaxed);
            let (seq, at, opus) = rx.recv_timeout(long).unwrap();
            assert!(at >= came, "from before anyone came");
            assert_eq!(sound.state(), AppSoundState::On { quiet: false });
            first.push((seq, opus));
            // The last one leaves: word that it stopped, and then nothing.
            wanted.store(false, Ordering::Relaxed);
            settle(AppSoundState::Waiting);
            assert!(rx.try_iter().last().unwrap().2.is_empty());
            assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        }
        // The next one starts as cleanly as the first: nothing carried over but the numbering.
        assert!(first[1].0 > first[0].0);
        assert_eq!(first[1].1, first[0].1);
        // Dropping it doesn't wait for anyone to come.
        let dropping = Instant::now();
        drop(sound);
        assert!(dropping.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_source_that_may_no_longer_be_captured_ends_the_wait() {
        let (mut pipe, _, _) = pipe();
        pipe.wanted = Box::new(|| false);
        let stop = AtomicBool::new(false);
        assert_eq!(pipe.wait(&stop, || Err("the application closed".into())), Err("the application closed".into()));
    }
}
