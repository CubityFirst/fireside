//! Streaming sample rate conversion between the device rate and the 48 kHz the codec uses.
//!
//! Linear interpolation. It's cheap and adequate for speech; most devices run at 48 kHz anyway,
//! in which case samples pass through untouched.

#[derive(Debug, Clone)]
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Position of the next output sample, in input samples after `prev`.
    pos: f64,
    /// Last input sample of the previous block.
    prev: f32,
    passthrough: bool,
}

impl Resampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        Self { step: from_rate as f64 / to_rate as f64, pos: 1.0, prev: 0.0, passthrough: from_rate == to_rate }
    }

    /// Converts `input`, appending to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut impl Extend<f32>) {
        if self.passthrough {
            out.extend(input.iter().copied());
            return;
        }
        if input.is_empty() {
            return;
        }
        // Index 0 is `prev`, index i (1..=n) is input[i - 1].
        let at = |i: usize| if i == 0 { self.prev } else { input[i - 1] };
        let n = input.len() as f64;
        let mut produced = Vec::with_capacity((n / self.step) as usize + 2);
        while self.pos <= n {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let a = at(i);
            let b = if i < input.len() { at(i + 1) } else { a };
            produced.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        out.extend(produced);
        self.pos -= n;
        self.prev = input[input.len() - 1];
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
}
