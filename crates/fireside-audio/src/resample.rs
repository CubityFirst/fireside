//! Streaming sample rate conversion between the device rate and the 48 kHz the codec uses.
//!
//! Linear interpolation. It's cheap and adequate for speech; most devices run at 48 kHz anyway,
//! in which case samples pass through untouched.

#[derive(Debug, Clone)]
pub struct Resampler {
    /// Input frames per output frame.
    step: f64,
    /// Position of the next output frame, in input frames after `prev`.
    pos: f64,
    /// Interleaved channels, 1 or 2.
    channels: usize,
    /// Last input frame of the previous block.
    prev: [f32; 2],
    passthrough: bool,
    /// Output staging, reused so the audio callbacks don't allocate.
    produced: Vec<f32>,
}

impl Resampler {
    /// A mono resampler.
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        Self::with_channels(from_rate, to_rate, 1)
    }

    /// A resampler for `channels` (1 or 2) interleaved channels.
    pub fn with_channels(from_rate: u32, to_rate: u32, channels: usize) -> Self {
        assert!((1..=2).contains(&channels), "1 or 2 channels");
        Self {
            step: from_rate as f64 / to_rate as f64,
            pos: 1.0,
            channels,
            prev: [0.0; 2],
            passthrough: from_rate == to_rate,
            produced: Vec::new(),
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Frames still to come out that are partly made from what already went in.
    pub fn leftover(&self) -> usize {
        if self.passthrough { 0 } else { ((1.0 - self.pos) / self.step).ceil().max(0.0) as usize }
    }

    /// Converts `input` (interleaved, whole frames), appending to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut impl Extend<f32>) {
        if self.passthrough {
            out.extend(input.iter().copied());
            return;
        }
        let ch = self.channels;
        let frames = input.len() / ch;
        if frames == 0 {
            return;
        }
        // Frame 0 is `prev`, frame i (1..=n) is input frame i - 1.
        let prev = self.prev;
        let at = |i: usize, c: usize| if i == 0 { prev[c] } else { input[(i - 1) * ch + c] };
        let n = frames as f64;
        self.produced.clear();
        while self.pos <= n {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let next = if i < frames { i + 1 } else { i };
            for c in 0..ch {
                let (a, b) = (at(i, c), at(next, c));
                self.produced.push(a + (b - a) * frac);
            }
            self.pos += self.step;
        }
        out.extend(self.produced.iter().copied());
        self.pos -= n;
        self.prev[..ch].copy_from_slice(&input[(frames - 1) * ch..frames * ch]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_at_equal_rates() {
        let mut r = Resampler::new(48_000, 48_000);
        let mut out = Vec::new();
        r.process(&[0.1, 0.2, 0.3], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn converts_lengths_over_many_blocks() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (16_000, 48_000), (96_000, 48_000)] {
            let mut r = Resampler::new(from, to);
            let mut out = Vec::new();
            let block = vec![0.0; 441];
            let blocks = 200;
            for _ in 0..blocks {
                r.process(&block, &mut out);
            }
            let expected = (441 * blocks) as f64 * to as f64 / from as f64;
            assert!((out.len() as f64 - expected).abs() <= 2.0, "{from}->{to}: {} vs {expected}", out.len());
        }
    }

    #[test]
    fn interpolates_a_ramp() {
        let mut r = Resampler::new(1, 2);
        let mut out = Vec::new();
        r.process(&[0.0, 1.0], &mut out);
        r.process(&[2.0], &mut out);
        // Upsampling by two: midpoints appear between the originals (after the first sample).
        assert_eq!(out, vec![0.0, 0.5, 1.0, 1.5, 2.0]);
    }

    #[test]
    fn knows_how_much_is_left_over() {
        for rate in [8_000, 16_000, 44_100, 48_000, 96_000] {
            let mut r = Resampler::new(rate, 48_000);
            let mut out = Vec::new();
            for len in [441, 100, 7, 333] {
                r.process(&vec![1.0; len], &mut out);
                let leftover = r.leftover();
                out.clear();
                r.process(&[0.0; 50], &mut out);
                assert!(out[leftover..].iter().all(|&s| s == 0.0), "{rate} Hz: more than {leftover}");
                // Rounding can make it one more than it is.
                assert!(out[..leftover.max(1) - 1].iter().all(|&s| s > 0.0), "{rate} Hz: less than {leftover}");
            }
        }
    }

    #[test]
    fn keeps_stereo_channels_apart() {
        let mut r = Resampler::with_channels(1, 2, 2);
        let mut out = Vec::new();
        // Left ramps up, right ramps down.
        r.process(&[0.0, 0.0, 1.0, -1.0], &mut out);
        r.process(&[2.0, -2.0], &mut out);
        assert_eq!(out, vec![0.0, 0.0, 0.5, -0.5, 1.0, -1.0, 1.5, -1.5, 2.0, -2.0]);
        let mut down = Resampler::with_channels(96_000, 48_000, 2);
        let mut out = Vec::new();
        down.process(&[0.25, -0.25].repeat(960), &mut out);
        assert!(out.len().is_multiple_of(2) && (478..=482).contains(&(out.len() / 2)), "{}", out.len());
        assert!(out.chunks(2).all(|f| f[0] == -f[1]));
    }
}
