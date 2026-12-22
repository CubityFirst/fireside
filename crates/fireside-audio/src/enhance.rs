//! Cleans up the microphone on desktops: echo cancellation, then noise suppression. (Browsers do
//! both themselves, before the page sees the audio; see `web`.)
//!
//! - **Echo cancellation** is WebRTC's AEC3 ([`sonora`]). It subtracts what the speakers play
//!   from what the microphone hears, so it needs that signal: the output callback hands over every
//!   tick it plays, exactly as mixed, through a [`Ring`] ([`Reference`]).
//! - **Noise suppression** is RNNoise ([`nnnoiseless`]), a small neural network that pulls voices
//!   out of noise, then WebRTC's suppressor. RNNoise does most while someone talks, but with
//!   nobody talking it can take a steady hiss for a voice and let nearly all of it through; the
//!   second is simpler and always takes 12 dB off a steady noise. This runs after the
//!   canceller, which has to see the echo as the room made it.
//!
//! Both work on 10 ms blocks at 48 kHz and delay the microphone a little: about 9 ms for the
//! first and 17 ms for the second (`tests/mic_processing.rs` measures it). One that's off costs no
//! time and no delay. Everything is allocated in [`Enhancer::new`], off the audio callback, or in
//! the callback's very first frame, so switching one on or off mid-call only fades it in or out.

use std::cell::Cell;
use std::sync::Arc;

use nnnoiseless::DenoiseState;
use sonora::config::{EchoCanceller, MaxProcessingRate, NoiseSuppression, NoiseSuppressionLevel, Pipeline};
use sonora::{AudioProcessing, StreamConfig};

use crate::SAMPLE_RATE;
use crate::ring::Ring;

/// Samples per channel in a block: 10 ms.
const BLOCK: usize = (SAMPLE_RATE / 100) as usize;
/// Blocks echo cancellation runs unheard after it's switched on, to find the echo and forget
/// what's left in it from the last time.
const ECHO_WARM_UP: u8 = 30;
/// The same for noise suppression. Switched on while you talk, it takes some of your voice for
/// the background and only sorts that out in its first two seconds.
const NOISE_WARM_UP: u8 = 200;
/// How far back the sound that comes out of each stage can have gone in, in samples: 25 and
/// 35 ms. That's when what went in earlier has rung out, all but the last of
/// the high-pass filters both have: a voice is 40 dB down in all after both, and more than that
/// above 150 Hz.
const ECHO_REACH: u64 = 1200;
const NOISE_REACH: u64 = 1680;
/// Blocks that takes in for noise suppression, with the one going in.
const NOISE_BLOCKS: usize = NOISE_REACH.div_ceil(BLOCK as u64) as usize + 1;
/// Interleaved stereo samples in a block of what's playing.
const REFERENCE_BLOCK: usize = BLOCK * 2;

/// Whether a stage is running, so switching it fades instead of clicking.
#[derive(Clone, Copy)]
enum Switch {
    /// Nothing has come through yet, so there's nothing to fade from.
    Fresh,
    Off,
    /// Blocks still to run unheard.
    Warming(u8),
    On,
}

/// What to do with a stage's output for one block.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mix {
    Skip,
    Unheard,
    FadeIn,
    Full,
    FadeOut,
}

impl Switch {
    fn next(&mut self, want: bool, warm_up: u8) -> Mix {
        let (next, mix) = match (*self, want) {
            (Self::Fresh, true) => (Self::On, Mix::Full),
            (Self::Fresh | Self::Off | Self::Warming(_), false) => (Self::Off, Mix::Skip),
            (Self::Off, true) => (Self::Warming(warm_up - 1), Mix::Unheard),
            (Self::Warming(0), true) => (Self::On, Mix::FadeIn),
            (Self::Warming(n), true) => (Self::Warming(n - 1), Mix::Unheard),
            (Self::On, true) => (Self::On, Mix::Full),
            (Self::On, false) => (Self::Off, Mix::FadeOut),
        };
        *self = next;
        mix
    }
}

impl Mix {
    /// Whether any of a stage's output is heard.
    fn is_heard(self) -> bool {
        !matches!(self, Self::Skip | Self::Unheard)
    }

    /// Replaces the `dry` channels with the stage's output as far as this says.
    fn apply(self, dry: &mut [[f32; BLOCK]], wet: &[[f32; BLOCK]]) {
        for (dry, wet) in dry.iter_mut().zip(wet) {
            for (i, (d, w)) in dry.iter_mut().zip(wet).enumerate() {
                let t = (i + 1) as f32 / BLOCK as f32;
                *d += (w - *d)
                    * match self {
                        Self::Skip | Self::Unheard => 0.0,
                        Self::FadeIn => t,
                        Self::Full => 1.0,
                        Self::FadeOut => 1.0 - t,
                    };
            }
        }
    }
}

/// The least there has been of something over a stretch of blocks.
struct Low {
    over: u32,
    seen: u32,
    low: usize,
}

impl Low {
    fn new(over: u32) -> Self {
        Self { over, seen: 0, low: usize::MAX }
    }

    /// The lowest of the stretch that ends with this value, if one does.
    fn update(&mut self, value: usize) -> Option<usize> {
        self.low = self.low.min(value);
        self.seen += 1;
        (self.seen == self.over).then(|| std::mem::replace(self, Self::new(self.over)).low)
    }
}

/// What the speakers play, block by block in step with the microphone's.
///
/// The two devices run on their own clocks and hand over audio in lumps, so the queue between
/// them grows and shrinks. The canceller finds the delay by itself, but what's played has to
/// reach it before its own echo does, and after a jump in the delay echo leaks for a second or
/// two. So the queue is left alone as far as possible. When it's empty a block of silence goes
/// in instead, which leaves one more queued from then on; and only when at least two have sat
/// there unneeded for a while are they dropped, all but one. That's once every half minute with
/// clocks as far apart as 300 ppm, and every few minutes with ordinary ones.
struct Reference {
    ring: Arc<Ring>,
    /// Scratch for a block as it's queued.
    stereo: [f32; REFERENCE_BLOCK],
    /// Finds a backlog, from the microphone stalling, soon, and a slow surplus eventually.
    soon: Low,
    eventually: Low,
}

impl Reference {
    /// Blocks that are certainly a backlog: longer than the devices' own buffers usually are
    /// together, so that echoes could arrive before their sound.
    const BACKLOG: usize = 5;

    fn new(ring: Arc<Ring>) -> Self {
        ring.clear();
        Self { ring, stereo: [0.0; REFERENCE_BLOCK], soon: Low::new(50), eventually: Low::new(1000) }
    }

    /// Fills `out` with the next block, or silence when nothing is playing. Both sides
    /// together: a microphone hears the sum, and working out each side's own path from
    /// it leaves far more echo behind, as they're so alike. (Only a sound with its sides exactly
    /// opposed is lost by this.)
    fn next(&mut self, out: &mut [f32; BLOCK]) {
        if !self.ring.pop(&mut self.stereo) {
            self.stereo.fill(0.0);
        }
        for (o, [l, r]) in out.iter_mut().zip(self.stereo.as_chunks::<2>().0) {
            *o = (l + r) * 0.5;
        }
        let left = self.ring.len() / REFERENCE_BLOCK;
        let soon = self.soon.update(left).filter(|&low| low >= Self::BACKLOG);
        let eventually = self.eventually.update(left).filter(|&low| low >= 2);
        if let Some(spare) = soon.or(eventually) {
            self.ring.skip((spare - 1) * REFERENCE_BLOCK);
        }
    }
}

/// Echo cancellation and noise suppression for one microphone stream.
pub struct Enhancer {
    channels: usize,
    reference: Reference,
    canceller: Box<AudioProcessing>,
    /// One per channel, so stereo stays stereo.
    denoisers: Vec<Box<DenoiseState<'static>>>,
    suppressor: Box<AudioProcessing>,
    echo: Switch,
    noise: Switch,
    /// How old the sound was that went into noise suppression, the latest block first. It holds
    /// on to it, so echo cancellation going on or off shows only later.
    went_in: [u64; NOISE_BLOCKS],
}

impl Enhancer {
    /// For a microphone with `channels` (1 or 2). `played` is what the speakers play: 48 kHz
    /// interleaved stereo, after mixing and volume. Allocates everything it will need.
    pub fn new(channels: usize, played: Arc<Ring>) -> Self {
        let webrtc = |config: sonora::Config| {
            // 48 kHz inside too: the default of 32 kHz would cut the top off Opus Music.
            let pipeline =
                Pipeline { maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz, ..Pipeline::default() };
            let built = AudioProcessing::builder()
                .config(sonora::Config { pipeline, ..config })
                .capture_config(StreamConfig::new(SAMPLE_RATE, channels as u16))
                .render_config(StreamConfig::new(SAMPLE_RATE, 1))
                .build();
            Box::new(built)
        };
        let noise_suppression = NoiseSuppression { level: NoiseSuppressionLevel::Moderate, ..Default::default() };
        Self {
            channels,
            reference: Reference::new(played),
            canceller: webrtc(sonora::Config {
                echo_canceller: Some(EchoCanceller::default()),
                ..sonora::Config::default()
            }),
            denoisers: (0..channels).map(|_| DenoiseState::new()).collect(),
            suppressor: webrtc(sonora::Config {
                noise_suppression: Some(noise_suppression),
                ..sonora::Config::default()
            }),
            echo: Switch::Fresh,
            noise: Switch::Fresh,
            went_in: [0; NOISE_BLOCKS],
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Processes `frame` in place: any number of 10 ms blocks, interleaved. Returns how many
    /// samples earlier the oldest sound in it now was captured.
    pub fn process(&mut self, frame: &mut [f32], echo_cancellation: bool, noise_suppression: bool) -> u64 {
        warm_up_thread();
        frame
            .chunks_exact_mut(BLOCK * self.channels)
            .map(|block| self.block(block, echo_cancellation, noise_suppression))
            .fold(0, u64::max)
    }

    fn block(&mut self, block: &mut [f32], echo_cancellation: bool, noise_suppression: bool) -> u64 {
        let echo = self.echo.next(echo_cancellation, ECHO_WARM_UP);
        let noise = self.noise.next(noise_suppression, NOISE_WARM_UP);
        if echo == Mix::Skip {
            self.reference.ring.clear();
        }
        self.went_in.rotate_right(1);
        self.went_in[0] = if echo.is_heard() { ECHO_REACH } else { 0 };
        let mut reach = self.went_in[0];
        if noise.is_heard() {
            // From the start of each block that went in to the end of this one, or as far back as
            // it goes.
            for (n, age) in (1..).zip(self.went_in) {
                reach = reach.max(age + (n * BLOCK as u64 - 1).min(NOISE_REACH));
            }
        }
        if (echo, noise) == (Mix::Skip, Mix::Skip) {
            return reach;
        }
        let mut audio = [[0.0; BLOCK]; 2];
        let audio = &mut audio[..self.channels];
        for (c, plane) in audio.iter_mut().enumerate() {
            for (s, i) in plane.iter_mut().zip(block.iter().skip(c).step_by(self.channels)) {
                *s = *i;
            }
        }
        if echo != Mix::Skip {
            let (mut played, mut unused) = ([0.0; BLOCK], [0.0; BLOCK]);
            self.reference.next(&mut played);
            let taken = self.canceller.process_render_f32(&[&played], &mut [&mut unused]);
            debug_assert!(taken.is_ok(), "{taken:?}");
            let clean = process(&mut self.canceller, audio);
            echo.apply(audio, &clean);
        }
        if noise != Mix::Skip {
            let mut voices = [[0.0; BLOCK]; 2];
            for ((plane, voice), denoiser) in audio.iter().zip(&mut voices).zip(&mut self.denoisers) {
                // RNNoise works in 16-bit units.
                denoiser.process_frame(voice, &plane.map(|s| s * 32_768.0));
                *voice = voice.map(|s| s / 32_768.0);
            }
            let clean = process(&mut self.suppressor, &voices[..self.channels]);
            noise.apply(audio, &clean);
        }
        for (c, plane) in audio.iter().enumerate() {
            for (o, s) in block.iter_mut().skip(c).step_by(self.channels).zip(plane) {
                *o = *s;
            }
        }
        reach
    }
}

/// RNNoise's Fourier transforms keep their tables and scratch space per thread, made the first
/// time they're used there. That has to be as a stream's callback starts, and not when noise
/// suppression is switched on in the middle of a call.
fn warm_up_thread() {
    thread_local!(static WARM: Cell<bool> = const { Cell::new(false) });
    if !WARM.replace(true) {
        // Anything but silence, which it takes a short cut for.
        let sound = std::array::from_fn::<f32, BLOCK, _>(|i| if i % 64 < 32 { 3_000.0 } else { -3_000.0 });
        let mut denoiser = DenoiseState::new();
        for _ in 0..3 {
            denoiser.process_frame(&mut [0.0; BLOCK], &sound);
        }
    }
}

/// Runs one block of the microphone, by channel, through a WebRTC stage.
fn process(stage: &mut AudioProcessing, audio: &[[f32; BLOCK]]) -> [[f32; BLOCK]; 2] {
    let mut out = [[0.0; BLOCK]; 2];
    let [left, right] = &mut out;
    let done = match audio {
        [l, r] => stage.process_capture_f32(&[l, r], &mut [left, right]),
        _ => stage.process_capture_f32(&[&audio[0]], &mut [left]),
    };
    // Only a wrong format fails, and this one is fixed.
    debug_assert!(done.is_ok(), "{done:?}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mixer::Mixer;

    #[test]
    fn a_stage_warms_up_unheard_and_fades() {
        let mut switch = Switch::Fresh;
        let mut next = |want| switch.next(want, 30);
        // Wanted from the start: nothing to fade from.
        assert_eq!(next(true), Mix::Full);
        assert_eq!(next(false), Mix::FadeOut);
        assert_eq!(next(false), Mix::Skip);
        assert!((0..30).all(|_| next(true) == Mix::Unheard));
        assert_eq!([next(true), next(true)], [Mix::FadeIn, Mix::Full]);
        // Changing your mind before it was heard leaves nothing to fade out.
        next(false);
        next(true);
        assert_eq!(next(false), Mix::Skip);
    }

    /// Follows every sample through both stages, however they're switched: how old the oldest
    /// thing is that each comes out made from.
    #[test]
    fn knows_how_old_what_it_holds_is() {
        let mut enhancer = Enhancer::new(1, Mixer::new().played());
        // As after a warm-up, which is unheard and only takes time here.
        let mut seed = 1u32;
        let mut heard: Vec<u64> = Vec::new();
        let (mut echo, mut noise) = (true, true);
        let mut kinds = [0; 4];
        for block in 0..2000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            match (seed >> 16) % 24 {
                0 | 1 => echo = !echo,
                2 if block % 5 == 0 => noise = !noise,
                _ => {}
            }
            for switch in [&mut enhancer.echo, &mut enhancer.noise] {
                if let Switch::Warming(left) = switch {
                    *left = (*left).min(3);
                }
            }
            let was = (enhancer.echo, enhancer.noise);
            let reach = enhancer.process(&mut [0.0; BLOCK], echo, noise);
            let mut mixes = was;
            let echo_heard = mixes.0.next(echo, ECHO_WARM_UP).is_heard();
            let noise_heard = mixes.1.next(noise, NOISE_WARM_UP).is_heard();
            heard.extend([if echo_heard { ECHO_REACH } else { 0 }; BLOCK]);
            let from = block * BLOCK;
            let oldest = (from..from + BLOCK).map(|out| {
                let first = if noise_heard { out.saturating_sub(NOISE_REACH as usize) } else { out };
                // The first it holds of each block is the oldest of that block.
                let firsts = (first.next_multiple_of(BLOCK)..=out).step_by(BLOCK).chain([first]);
                firsts.map(|went_in| (out - went_in) as u64 + heard[went_in]).max().unwrap()
            });
            // Right at the start there's nothing older than the stream.
            if block >= 4 {
                assert_eq!(reach, oldest.max().unwrap(), "block {block}");
            }
            kinds[usize::from(echo_heard) + 2 * usize::from(noise_heard)] += 1;
        }
        assert!(kinds.iter().all(|&n| n > 100), "{kinds:?}");
    }

    /// Reads `seconds` of a queue filled in 20 ms ticks by a clock `ppm` off, starting with
    /// `ahead` blocks in it. Returns the blocks queued after each read, and which reads came
    /// out silent.
    fn drain(ppm: f64, ahead: usize, seconds: usize) -> (Vec<usize>, Vec<usize>) {
        let ring = Arc::new(Ring::new(48_000));
        let mut reference = Reference::new(ring.clone());
        (0..ahead).for_each(|_| assert!(ring.push(&[0.5; REFERENCE_BLOCK])));
        let mut out = [0.0; BLOCK];
        let (mut due, mut queued, mut silent) = (0.0, Vec::new(), Vec::new());
        for i in 0..seconds * 100 {
            due += 0.5 * (1.0 + ppm * 1e-6);
            if due >= 1.0 {
                due -= 1.0;
                assert!(ring.push(&[0.5; REFERENCE_BLOCK * 2]));
            }
            reference.next(&mut out);
            if out[0] == 0.0 {
                silent.push(i);
            }
            queued.push(ring.len() / REFERENCE_BLOCK);
        }
        (queued, silent)
    }

    #[test]
    fn the_reference_neither_runs_dry_nor_piles_up() {
        // Clocks that agree never need a correction once it's going.
        let (queued, silent) = drain(0.0, 0, 300);
        assert!(silent.iter().all(|&i| i < 3) && queued.iter().all(|&q| q < 3), "{silent:?}");
        for ppm in [-300.0, 300.0] {
            let (queued, silent) = drain(ppm, 0, 300);
            // 300 ppm over five minutes is nine blocks.
            assert!(silent.len() <= 10, "{ppm} ppm: silent at {silent:?}");
            assert!(queued.iter().all(|&q| q < 5), "{ppm} ppm: up to {:?}", queued.iter().max());
        }
        // The microphone stalled while 200 ms played: dropped within a second.
        let (queued, _) = drain(0.0, 20, 2);
        assert!(queued[0] >= 19 && queued[100..].iter().all(|&q| q < 4));
    }

    #[test]
    fn nothing_playing_is_silence() {
        let mut out = [1.0; BLOCK];
        Reference::new(Arc::new(Ring::new(4096))).next(&mut out);
        assert_eq!(out, [0.0; BLOCK]);
    }
}
