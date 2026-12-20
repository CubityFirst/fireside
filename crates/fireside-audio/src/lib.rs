//! Fireside voice audio. No UI code and no networking: the caller hands in received datagrams
//! and sends the ones this produces.
//!
//! - **Capture:** the microphone (any rate, any channel count) is downmixed and resampled to
//!   48 kHz mono, cut into 20 ms frames, gated by voice activity ([`vad`]) or push-to-talk, and
//!   Opus-encoded ([`codec`]) with the channel's [`fireside_proto::VoiceSettings`]. Each talk
//!   burst ends with one empty Opus payload. See [`capture`].
//! - **Playback:** each sender gets a [`jitter`] buffer and an Opus decoder; the [`mixer`]
//!   applies per-user mute and volume and sums them, and the result is resampled to the output
//!   device.
//! - **Threads:** [`Audio`] runs on its own threads (device control, encoding, and the device
//!   callbacks). Its methods never block for long, so it's safe to call from async code.
//!
//! Opus comes from [`opus_rs`], a pure-Rust port of libopus, so building needs no C toolchain
//! beyond what cpal itself wants (ALSA headers on Linux).

pub mod capture;
pub mod codec;
pub mod cues;
mod device;
mod engine;
pub mod jitter;
pub mod mixer;
pub mod resample;
pub mod vad;

pub use cues::Cue;
pub use device::list_devices;
pub use engine::{Audio, AudioEvent, AudioSettings};

/// Sample rate of everything between the device conversions.
pub const SAMPLE_RATE: u32 = 48_000;
/// Opus frame length.
pub const FRAME_MS: u32 = 20;
/// Samples per frame at [`SAMPLE_RATE`], mono.
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE * FRAME_MS / 1000) as usize;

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
