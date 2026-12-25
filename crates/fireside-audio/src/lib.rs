//! Fireside voice audio. No UI code and no networking: the caller hands in received datagrams
//! and sends the ones this produces.
//!
//! - **Capture:** the microphone (any rate, any channel count) is folded to mono or stereo,
//!   resampled to 48 kHz, cut into 20 ms frames, cleaned of echo and noise (`enhance`, with
//!   `strong` for the strong level; browsers do it themselves), gated by voice activity ([`vad`]) or push-to-talk, and Opus-encoded
//!   ([`codec`]) with the channel's
//!   [`fireside_proto::VoiceSettings`]: mono for Opus Voice, stereo for Opus Music, in 20 ms
//!   packets or 10 ms ones at the highest bitrates. Each talk burst ends with one empty Opus
//!   payload. See [`capture`].
//! - **Playback:** each sender gets a [`jitter`] buffer and a stereo Opus decoder, which reads
//!   each packet's length and channel count from the packet itself; the [`mixer`] applies
//!   per-user mute and volume and sums them in stereo, and the result is resampled and mapped
//!   to the output device's channels.
//! - **Screen shares:** [`app_sound`] captures a shared application's sound, and [`stream_sound`]
//!   plays the ones being watched in step with their pictures, mixed in beside voice.
//! - **Threads:** [`Audio`] opens and closes devices on a thread of its own, and encodes and mixes in the
//!   devices' callbacks. Its methods never block for long, so it's safe to call from async code.
//!
//! Opus comes from [`opus_rs`], a pure-Rust port of libopus, so building needs no C toolchain
//! beyond what cpal itself wants (ALSA headers on Linux).

#[cfg(not(target_arch = "wasm32"))]
pub mod app_sound;
pub mod capture;
pub mod codec;
pub mod cues;
#[cfg(not(target_arch = "wasm32"))]
mod device;
#[cfg(not(target_arch = "wasm32"))]
mod engine;
#[cfg(not(target_arch = "wasm32"))]
pub mod enhance;
pub mod gate;
pub mod jitter;
#[cfg(not(target_arch = "wasm32"))]
mod microphone;
pub mod mixer;
pub mod resample;
pub mod ring;
mod settings;
pub mod sound;
pub mod stream_sound;
#[cfg(not(target_arch = "wasm32"))]
pub mod strong;
pub mod vad;
pub mod voice_message;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(any(test, target_arch = "wasm32"))]
mod web_state;

#[cfg(all(test, not(target_arch = "wasm32")))]
extern crate self as fireside_audio;
/// The made-up sounds of the integration tests, which know this crate by its name.
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../tests/support/mod.rs"]
mod support;

pub use cues::Cue;
#[cfg(not(target_arch = "wasm32"))]
pub use device::list_devices;
#[cfg(not(target_arch = "wasm32"))]
pub use engine::Audio;
pub use settings::{AudioDevice, AudioEvent, AudioSettings, NoiseSuppression};
#[cfg(target_arch = "wasm32")]
pub use web::Audio;

/// Sample rate of everything between the device conversions.
pub const SAMPLE_RATE: u32 = 48_000;
/// Length of a capture frame and a mixer tick. Opus packets are this long, or half that at the
/// highest Opus Music bitrates.
pub const FRAME_MS: u32 = 20;
/// Samples per frame at [`SAMPLE_RATE`], per channel.
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE * FRAME_MS / 1000) as usize;

/// How late a microphone is taken to be, at most, if what it says can't be true.
const MOST_LATE: std::time::Duration = std::time::Duration::from_secs(2);
/// How long it's taken to if it doesn't say.
const UNSAID: std::time::Duration = std::time::Duration::from_millis(20);

/// Where received voice came from: a session on one server connection. Session ids are only
/// unique per server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Source {
    /// The caller's id for the connection.
    pub server: u64,
    pub session: u32,
}

/// When the microphone transmits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransmitMode {
    /// When the level crosses the threshold, with a short hangover.
    #[default]
    VoiceActivity,
    /// Only while the push-to-talk key is held.
    PushToTalk,
}

/// Local playback settings for one person.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalUser {
    pub muted: bool,
    /// 0.0 to 2.0.
    pub volume: f32,
}

impl Default for LocalUser {
    fn default() -> Self {
        Self { muted: false, volume: 1.0 }
    }
}
