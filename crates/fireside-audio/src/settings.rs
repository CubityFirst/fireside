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

/// A microphone or speakers, as listed or as chosen.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AudioDevice {
    pub name: String,
    /// The system's own name for it, which tells it from others called the same. `None` if only the
    /// name is known.
    pub id: Option<String>,
}

impl From<&str> for AudioDevice {
    fn from(name: &str) -> Self {
        Self { name: name.to_owned(), id: None }
    }
}

impl AudioDevice {
    /// Finds this one among `devices`: the one with its name and id, else the first with its name, as
    /// ids can change when a device is plugged in elsewhere or the computer restarts.
    pub fn find<T>(&self, devices: impl IntoIterator<Item = (AudioDevice, T)>) -> Option<T> {
        let mut first = None;
        for (device, found) in devices {
            if device.name != self.name {
                continue;
            }
            if self.id.is_none() || device.id == self.id {
                return Some(found);
            }
            first.get_or_insert(found);
        }
        first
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
    Devices { inputs: Vec<AudioDevice>, outputs: Vec<AudioDevice> },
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
    pub input_device: Option<AudioDevice>,
    pub output_device: Option<AudioDevice>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_with_the_same_name_are_told_apart() {
        let device = |name: &str, id: &str| AudioDevice { name: name.into(), id: Some(id.into()) };
        let listed = [device("HDMI", "hw:2"), device("Headset", "hw:0"), device("Headset", "hw:1")];
        let find = |wanted: AudioDevice| wanted.find(listed.iter().cloned().zip(0..));
        assert_eq!(find(device("Headset", "hw:1")), Some(2));
        // Chosen before ids were kept.
        assert_eq!(find("Headset".into()), Some(1));
        // Its id has changed, or is another device's now.
        assert_eq!(find(device("Headset", "hw:3")), Some(1));
        assert_eq!(find(device("Headset", "hw:2")), Some(1));
        assert_eq!(find(device("Speakers", "hw:1")), None);
    }
}
