//! Keeps what you didn't mean to send from being sent: nothing captured before you unmuted, ended
//! a microphone test or pressed the push-to-talk key gets past [`Gate`], and nothing at all does
//! once you've muted, started a test or let go.
//!
//! What counts is when sound was captured, not when it's processed. Devices hand over audio late
//! and in lumps, frames straddle the moment you press a key, and cleaning up holds audio back. So
//! the gate knows where in the stream sound may be sent from, and a processed frame is let
//! through only once everything it was made from comes after that. Letting go closes it at once,
//! which loses what was still on its way.

/// Fade at the start of what's let through, in samples (2 ms), so that cutting in doesn't click.
const FADE: u64 = 96;

/// Where in a microphone stream sound may be sent from, counted in samples from its start.
#[derive(Debug, Default)]
pub struct Gate {
    from: Option<u64>,
}

impl Gate {
    pub fn is_open(&self) -> bool {
        self.from.is_some()
    }

    /// Sound captured from sample `at` on may be sent.
    pub fn open(&mut self, at: u64) {
        self.from = Some(at);
    }

    /// Nothing may be sent any more, wherever it is on its way.
    pub fn close(&mut self) {
        self.from = None;
    }

    /// Silences whatever in `frame` (interleaved, starting at sample `at`) may not be sent.
    /// It was made from sound captured up to `reach` samples earlier. Returns whether anything
    /// is left.
    pub fn pass(&self, frame: &mut [f32], channels: usize, at: u64, reach: u64) -> bool {
        let from = match self.from {
            None => {
                frame.fill(0.0);
                return false;
            }
            // Nothing came before the start of the stream.
            Some(0) => return true,
            Some(from) => from + reach,
        };
        if from + FADE <= at {
            return true;
        }
        let mut any = false;
        for (i, samples) in frame.chunks_exact_mut(channels).enumerate() {
            let since = (at + i as u64).saturating_sub(from).min(FADE);
            any |= since > 0;
            samples.iter_mut().for_each(|s| *s *= since as f32 / FADE as f32);
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which samples get through of a stream of ones, in frames of 960.
    fn through(gate: &Gate, reach: u64, frames: usize) -> Vec<f32> {
        let mut all = vec![1.0; 960 * frames];
        for (i, frame) in all.as_chunks_mut::<960>().0.iter_mut().enumerate() {
            let any = gate.pass(frame, 1, i as u64 * 960, reach);
            assert_eq!(any, frame.iter().any(|&s| s > 0.0));
        }
        all
    }

    #[test]
    fn lets_through_only_what_comes_after_it_opened() {
        for (from, reach) in [(1500, 0), (1500, 1000), (960, 0), (959, 0), (1, 5000)] {
            let mut gate = Gate::default();
            gate.open(from);
            let all = through(&gate, reach, 8);
            let first = (from + reach) as usize;
            assert!(all[..=first].iter().all(|&s| s == 0.0), "{from} + {reach}");
            assert!(all[first + 1] > 0.0 && all[first + 96..].iter().all(|&s| s == 1.0), "{from} + {reach}");
            assert!(all.windows(2).all(|w| (w[1] - w[0]).abs() < 0.02), "faded");
        }
    }

    #[test]
    fn nothing_is_lost_at_the_start_of_a_stream() {
        let mut gate = Gate::default();
        gate.open(0);
        assert!(through(&gate, 1000, 3).iter().all(|&s| s == 1.0));
    }

    #[test]
    fn closing_stops_everything() {
        let mut gate = Gate::default();
        gate.open(0);
        gate.close();
        assert!(!gate.is_open());
        assert!(through(&gate, 1000, 3).iter().all(|&s| s == 0.0));
    }
}
