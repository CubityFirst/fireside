//! What the engine reports and starts with, the same in both builds.

use crate::TransmitMode;

#[derive(Debug, Clone, PartialEq)]
pub enum AudioEvent {
    /// You started or stopped transmitting.
    LocalSpeaking(bool),
    /// Microphone level in dBFS, about 16 times a second while monitoring is on.
    InputLevel(f32),
    /// Answer to [`crate::Audio::list_devices`].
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
