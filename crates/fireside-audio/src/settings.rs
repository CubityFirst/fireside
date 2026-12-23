//! What the engine reports and starts with, the same in both builds.

use crate::TransmitMode;
use crate::voice_message::{End, Progress, Recording};

/// How hard background noise is taken out of the microphone. Browsers only have off and on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NoiseSuppression {
    Off,
    /// RNNoise and WebRTC's suppressor: next to no work.
    #[default]
    Standard,
    /// DeepFilterNet3: takes out more, keyboards above all, for more work and delay.
    Strong,
}

impl NoiseSuppression {
    pub fn is_on(self) -> bool {
        self != Self::Off
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    /// You started or stopped transmitting.
    LocalSpeaking(bool),
    /// Microphone levels in dBFS, about 16 times a second while monitoring is on.
    InputLevel {
        /// What would be sent, after cleaning up and volume.
        db: f32,
        /// What the device delivered, before either. [`crate::vad::SILENCE_DB`] is digital
        /// silence, which is also all that some systems give an app without permission.
        raw_db: f32,
    },
    /// How a recording is going, about 16 times a second.
    Recording(Progress),
    /// A recording ended: asked to ([`crate::Audio::finish_recording`]), or full.
    Recorded(Recording),
    /// How far a voice message has played, about 10 times a second.
    MessagePlaying { run: u64, ms: u32 },
    /// It isn't playing any more, without having been stopped.
    MessageEnded { run: u64, end: End },
    /// Answer to [`crate::Audio::list_devices`].
    Devices { inputs: Vec<String>, outputs: Vec<String> },
    /// The speakers couldn't be opened or failed while running. Reported once per failure; the
    /// engine keeps retrying quietly while the device is needed.
    Error(String),
    /// The same for the microphone.
    MicError(String),
    /// [`NoiseSuppression::Strong`] stopped: this computer can't keep up with it, or else it broke
    /// or couldn't be loaded. It's on standard until strong is asked for again
    /// ([`crate::Audio::set_cleanup`]).
    StrongSuppressionStopped { too_slow: bool },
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
    /// Take what the speakers play out of the microphone.
    pub echo_cancellation: bool,
    /// Take background noise out of the microphone.
    pub noise_suppression: NoiseSuppression,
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
            echo_cancellation: true,
            noise_suppression: NoiseSuppression::Standard,
        }
    }
}
