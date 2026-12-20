//! Voice activity detection: frame level in dBFS against a threshold, with light attack
//! smoothing and a hangover so the ends of words aren't clipped.

use crate::FRAME_MS;

/// Quietest level reported, in dBFS. Digital silence maps here instead of minus infinity.
pub const SILENCE_DB: f32 = -100.0;
/// How long transmission continues after the level drops below the threshold.
pub const HANGOVER_MS: u32 = 300;
/// Share of the gap to a louder level closed per frame. Below 1 so a single click doesn't open
/// the gate, high enough that speech onsets open it within a frame or two.
const ATTACK: f32 = 0.6;
/// Share of the gap to a quieter level closed per frame.
const RELEASE: f32 = 0.25;

/// RMS level of `samples` in dBFS (full scale = 1.0).
pub fn level_db(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return SILENCE_DB;
    }
    let mean_square = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
    if mean_square <= 0.0 { SILENCE_DB } else { (10.0 * mean_square.log10()).max(SILENCE_DB) }
}

/// [`level_db`] of interleaved audio: the louder channel's level, so a source panned to one side
/// reads as loud as it sounds.
pub fn level_db_interleaved(samples: &[f32], channels: usize) -> f32 {
    if channels <= 1 {
        return level_db(samples);
    }
    let frames = samples.len() / channels;
    if frames == 0 {
        return SILENCE_DB;
    }
    let mut sums = [0.0f32; 8];
    let channels = channels.min(sums.len());
    for frame in samples.chunks_exact(channels) {
        for (sum, s) in sums.iter_mut().zip(frame) {
            *sum += s * s;
        }
    }
    let loudest = sums[..channels].iter().fold(0.0f32, |m, &s| m.max(s)) / frames as f32;
    if loudest <= 0.0 { SILENCE_DB } else { (10.0 * loudest.log10()).max(SILENCE_DB) }
}

#[derive(Debug, Clone)]
pub struct Vad {
    threshold_db: f32,
    smoothed_db: f32,
    hangover_frames: u32,
    remaining: u32,
}

impl Vad {
    pub fn new(threshold_db: f32) -> Self {
        Self { threshold_db, smoothed_db: SILENCE_DB, hangover_frames: HANGOVER_MS / FRAME_MS, remaining: 0 }
    }

    pub fn set_threshold(&mut self, threshold_db: f32) {
        self.threshold_db = threshold_db;
    }

    pub fn threshold(&self) -> f32 {
        self.threshold_db
    }

    /// Feeds one frame's level (from [`level_db`]). Returns whether the gate is open.
    pub fn update(&mut self, level_db: f32) -> bool {
        let rate = if level_db > self.smoothed_db { ATTACK } else { RELEASE };
        self.smoothed_db += (level_db - self.smoothed_db) * rate;
        if self.smoothed_db >= self.threshold_db {
            self.remaining = self.hangover_frames;
            true
        } else if self.remaining > 0 {
            self.remaining -= 1;
            true
        } else {
            false
        }
    }

    /// The smoothed level the gate compares against the threshold.
    pub fn smoothed(&self) -> f32 {
        self.smoothed_db
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(amplitude: f32) -> Vec<f32> {
        (0..crate::FRAME_SAMPLES).map(|i| amplitude * (i as f32 * 0.07).sin()).collect()
    }

    #[test]
    fn levels() {
        assert_eq!(level_db(&[0.0; 960]), SILENCE_DB);
        assert_eq!(level_db(&[]), SILENCE_DB);
        assert!((level_db(&[1.0; 960])).abs() < 0.01);
        assert!((level_db(&[0.1; 960]) + 20.0).abs() < 0.01);
        // A full-scale sine is 3 dB below a full-scale square.
        assert!((level_db(&tone(1.0)) + 3.01).abs() < 0.1);
    }

    #[test]
    fn stereo_level_is_the_louder_side() {
        let left: Vec<f32> = tone(0.1).iter().flat_map(|&s| [s, 0.0]).collect();
        let right: Vec<f32> = tone(0.1).iter().flat_map(|&s| [0.0, s]).collect();
        let mono = level_db(&tone(0.1));
        assert!((level_db_interleaved(&left, 2) - mono).abs() < 0.01);
        assert!((level_db_interleaved(&right, 2) - mono).abs() < 0.01);
        assert_eq!(level_db_interleaved(&[0.0; 8], 2), SILENCE_DB);
        assert_eq!(level_db_interleaved(&tone(0.1), 1), mono);
    }

    #[test]
    fn opens_on_speech_and_holds_for_the_hangover() {
        let mut vad = Vad::new(-40.0);
        let loud = level_db(&tone(0.3));
        let quiet = level_db(&tone(0.0001));
        assert!(!vad.update(quiet));
        // Light attack: opens within a couple of frames, not necessarily the first.
        let opened = (0..3).position(|_| vad.update(loud));
        assert!(matches!(opened, Some(0..=1)), "opened at {opened:?}");
        // Keeps transmitting while the level decays and through the hangover...
        let mut open_frames = 0;
        while vad.update(quiet) {
            open_frames += 1;
            assert!(open_frames < 100, "never closed");
        }
        let hangover = HANGOVER_MS / FRAME_MS;
        assert!(open_frames >= hangover, "closed after {open_frames} frames");
        // ...then stays closed.
        assert!(!vad.update(quiet));
    }

    #[test]
    fn a_single_click_does_not_open_a_high_threshold() {
        let mut vad = Vad::new(-10.0);
        // One loud frame after silence: smoothing keeps it below a high threshold.
        assert!(!vad.update(-12.0));
        assert!(!vad.update(SILENCE_DB));
        assert!(vad.smoothed() < -10.0);
    }

    #[test]
    fn threshold_changes_apply() {
        let mut vad = Vad::new(-20.0);
        for _ in 0..10 {
            vad.update(-30.0);
        }
        assert!(vad.smoothed() < -20.0);
        vad.set_threshold(-35.0);
        assert!(vad.update(-30.0));
    }
}
