//! Join, leave and mention chimes, synthesized at [`SAMPLE_RATE`] so there are no sound files to ship.

use std::f32::consts::TAU;

use crate::SAMPLE_RATE;

/// A short sound for something happening in your voice channel, or someone pinging you.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    /// You joined (or moved to) a voice channel: two notes going up.
    Join,
    /// You left voice: the same notes going down.
    Leave,
    /// Someone joined your channel: a quieter, higher version of [`Cue::Join`].
    PeerJoin,
    /// Someone left your channel.
    PeerLeave,
    /// Someone mentioned you in chat: a bright fourth going up, apart from the voice cues.
    Mention,
}

/// Seconds between the two notes.
const STEP: f32 = 0.085;
/// How long each note rings.
const RING: f32 = 0.24;
const ATTACK: f32 = 0.004;
const DECAY: f32 = 0.065;

/// The cue as 48 kHz mono samples.
pub fn samples(cue: Cue) -> Vec<f32> {
    const D5: f32 = 587.33;
    const A5: f32 = 880.0;
    const E5: f32 = 659.25;
    const B5: f32 = 987.77;
    const G5: f32 = 783.99;
    const C6: f32 = 1046.5;
    let (notes, gain) = match cue {
        Cue::Join => ([D5, A5], 0.2),
        Cue::Leave => ([A5, D5], 0.2),
        Cue::PeerJoin => ([E5, B5], 0.1),
        Cue::PeerLeave => ([B5, E5], 0.1),
        Cue::Mention => ([G5, C6], 0.16),
    };
    let rate = SAMPLE_RATE as f32;
    let step = (STEP * rate) as usize;
    let ring = (RING * rate) as usize;
    let mut out = vec![0.0f32; step * (notes.len() - 1) + ring];
    for (i, freq) in notes.into_iter().enumerate() {
        for (n, sample) in out[i * step..i * step + ring].iter_mut().enumerate() {
            let t = n as f32 / rate;
            let envelope = (t / ATTACK).min(1.0) * (-t / DECAY).exp();
            // A touch of the octave above keeps it from sounding like a test tone.
            let tone = (TAU * freq * t).sin() + 0.2 * (TAU * 2.0 * freq * t).sin();
            *sample += gain * envelope * tone / 1.2;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cues_are_short_quiet_and_fade_out() {
        for cue in [Cue::Join, Cue::Leave, Cue::PeerJoin, Cue::PeerLeave, Cue::Mention] {
            let s = samples(cue);
            let secs = s.len() as f32 / SAMPLE_RATE as f32;
            assert!((0.2..0.5).contains(&secs), "{cue:?} lasts {secs}s");
            let peak = s.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            assert!(peak > 0.05 && peak < 0.5, "{cue:?} peaks at {peak}");
            assert!(s.last().unwrap().abs() < 0.01, "{cue:?} ends abruptly");
        }
    }

    #[test]
    fn leave_is_join_backwards_in_pitch() {
        assert_ne!(samples(Cue::Join), samples(Cue::Leave));
        assert_eq!(samples(Cue::Join).len(), samples(Cue::Leave).len());
    }
}
