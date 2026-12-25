//! Made-up sound and a made-up room for measuring microphone processing. Everything is computed
//! from fixed seeds: no recordings, the same samples on every run.

// Each test file uses its own part of this.
#![allow(dead_code)]

use std::f32::consts::{PI, TAU};

use fireside_audio::mixer::{Mixer, TICK_LEN};
use fireside_audio::resample::Resampler;

pub const RATE: usize = 48_000;

/// Repeatable noise in -1..1 (xorshift).
pub struct Noise(u64);

impl Noise {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }

    fn range(&mut self, low: f32, high: f32) -> f32 {
        low + (high - low) * (self.next() + 1.0) / 2.0
    }
}

/// A two-pole resonance: one formant of a vocal tract.
#[derive(Default)]
struct Formant([f32; 2]);

impl Formant {
    fn next(&mut self, x: f32, freq: f32, width: f32) -> f32 {
        let r = (-PI * width / RATE as f32).exp();
        let b = 2.0 * r * (TAU * freq / RATE as f32).cos();
        let c = -r * r;
        let y = (1.0 - b - c) * x + b * self.0[0] + c * self.0[1];
        self.0 = [y, self.0[0]];
        y
    }
}

/// Someone talking nonsense, as mono 48 kHz: a buzzing larynx through moving vowel formants, with
/// hissed consonants between syllables and a breath between phrases. `pitch` is their voice's
/// pitch in Hz. Peaks near 0.5.
pub fn speech(seed: u64, pitch: f32, seconds: f32) -> Vec<f32> {
    const VOWELS: [[f32; 3]; 6] = [
        [730.0, 1090.0, 2440.0],
        [270.0, 2290.0, 3010.0],
        [300.0, 870.0, 2240.0],
        [530.0, 1840.0, 2480.0],
        [570.0, 840.0, 2410.0],
        [660.0, 1720.0, 2410.0],
    ];
    let mut noise = Noise::new(seed);
    let total = (seconds * RATE as f32) as usize;
    let mut out = Vec::with_capacity(total + RATE);
    let mut tract: [Formant; 5] = Default::default();
    let (mut hiss_low, mut phase, mut glottis) = (0.0f32, 0.0f32, [0.0f32; 2]);
    let mut shape = VOWELS[0];
    while out.len() < total {
        for _ in 0..noise.range(4.0, 9.0) as usize {
            let target = VOWELS[noise.range(0.0, 5.99) as usize];
            let from = shape;
            shape = target;
            let voiced = (noise.range(0.13, 0.26) * RATE as f32) as usize;
            let hiss = if noise.next() > -0.2 { (noise.range(0.05, 0.1) * RATE as f32) as usize } else { 0 };
            let (loud, bend) = (noise.range(0.6, 1.0), noise.range(-0.12, 0.12));
            for i in 0..hiss + voiced {
                let mut sample = 0.0;
                if i < hiss {
                    let n = noise.next();
                    hiss_low += (n - hiss_low) * 0.45;
                    sample += 0.07 * (n - hiss_low) * (PI * i as f32 / hiss as f32).sin();
                }
                // Voicing starts with the end of the hiss.
                let v = i as f32 - hiss as f32;
                let t = (v / voiced as f32).clamp(0.0, 1.0);
                let f0 = pitch * (1.0 + bend * (t - 0.5) + 0.012 * noise.next());
                phase += f0 / RATE as f32;
                let mut pulse = 0.0;
                if phase >= 1.0 {
                    phase -= 1.0;
                    pulse = RATE as f32 / f0;
                }
                let envelope = if v < 0.0 { 0.0 } else { (PI * t).sin().powf(0.6) * loud };
                glottis[0] += (pulse * envelope - glottis[0]) * 0.035;
                glottis[1] += (glottis[0] - glottis[1]) * 0.12;
                let mut voice = glottis[1] + 0.004 * envelope * noise.next();
                let glide = (t * 3.0).min(1.0);
                for (k, formant) in tract.iter_mut().enumerate() {
                    let (freq, width) = match k {
                        0..3 => (from[k] + (shape[k] - from[k]) * glide, [70.0, 100.0, 140.0][k]),
                        3 => (3500.0, 220.0),
                        _ => (4600.0, 300.0),
                    };
                    voice = formant.next(voice, freq, width);
                }
                out.push(sample + voice);
            }
        }
        out.extend(std::iter::repeat_n(0.0, (noise.range(0.25, 0.6) * RATE as f32) as usize));
    }
    out.truncate(total);
    let peak = peak(&out);
    out.iter_mut().for_each(|s| *s *= 0.5 / peak);
    out
}

/// [`speech`] without its pauses: someone who never stops for breath.
pub fn babble(seed: u64, pitch: f32, seconds: f32) -> Vec<f32> {
    let mut out: Vec<f32> = speech(seed, pitch, seconds * 2.0).into_iter().filter(|&s| s != 0.0).collect();
    out.truncate((seconds * RATE as f32) as usize);
    out
}

/// The noise of a fan and air conditioning: rumbling, with a mains hum, `rms` loud.
pub fn fan(seed: u64, rms: f32, seconds: f32) -> Vec<f32> {
    let mut noise = Noise::new(seed);
    let (mut a, mut b) = (0.0f32, 0.0f32);
    let mut out: Vec<f32> = (0..(seconds * RATE as f32) as usize)
        .map(|i| {
            let n = noise.next();
            a += (n - a) * 0.02;
            b += (n - b) * 0.25;
            let t = i as f32 / RATE as f32;
            a * 2.0 + b * 0.35 + n * 0.06 + 0.02 * (TAU * 100.0 * t).sin() + 0.01 * (TAU * 200.0 * t).sin()
        })
        .collect();
    set_rms(&mut out, rms);
    out
}

/// Somebody typing: short clicks a few times a second, over a quiet hiss.
pub fn typing(seed: u64, peak: f32, seconds: f32) -> Vec<f32> {
    let mut noise = Noise::new(seed);
    let total = (seconds * RATE as f32) as usize;
    let mut out: Vec<f32> = (0..total).map(|_| 0.0006 * noise.next()).collect();
    let mut at = 0;
    loop {
        at += (noise.range(0.08, 0.25) * RATE as f32) as usize;
        let ring = noise.range(1800.0, 4200.0);
        if at + 1500 >= total {
            return out;
        }
        for i in 0..1500 {
            let t = i as f32 / RATE as f32;
            out[at + i] += peak * (-t * 450.0).exp() * (0.6 * (TAU * ring * t).sin() + 0.4 * noise.next());
        }
    }
}

pub fn set_rms(samples: &mut [f32], rms: f32) {
    let scale = rms / power(samples).sqrt() as f32;
    samples.iter_mut().for_each(|s| *s *= scale);
}

pub fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |peak, s| peak.max(s.abs()))
}

pub fn power(samples: &[f32]) -> f64 {
    samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / samples.len().max(1) as f64
}

pub fn db(ratio: f64) -> f64 {
    10.0 * ratio.max(1e-12).log10()
}

pub fn add(a: &[f32], b: &[f32]) -> Vec<f32> {
    a.iter().zip(b).map(|(a, b)| a + b).collect()
}

/// How many samples later than `reference` it shows up in `out`, up to 40 ms, by correlation.
pub fn delay(reference: &[f32], out: &[f32]) -> usize {
    let n = reference.len().min(out.len()) - 1920;
    let score =
        |lag: usize| -> f64 { (0..n).step_by(3).map(|i| f64::from(reference[i]) * f64::from(out[i + lag])).sum() };
    (0..1920).map(|lag| (lag, score(lag))).max_by(|a, b| a.1.total_cmp(&b.1)).unwrap().0
}

/// How much of `out` is `wanted` (already lined up) rather than anything else, in dB, whatever
/// its volume.
pub fn clarity(wanted: &[f32], out: &[f32]) -> f64 {
    let dot: f64 = wanted.iter().zip(out).map(|(a, b)| f64::from(*a) * f64::from(*b)).sum();
    let wanted_power: f64 = wanted.iter().map(|&s| f64::from(s).powi(2)).sum();
    let gain = dot / wanted_power;
    let rest: f64 = wanted.iter().zip(out).map(|(a, b)| (f64::from(*b) - gain * f64::from(*a)).powi(2)).sum();
    db(gain * gain * wanted_power / rest)
}

/// One device's clock and buffers.
#[derive(Clone, Copy)]
pub struct DeviceSpec {
    pub rate: u32,
    /// How fast its clock runs, in parts per million off true.
    pub ppm: f64,
    /// Length of each callback's audio in frames.
    pub period: usize,
    /// Time between a callback and its audio reaching the air (or the other way), in ms.
    pub latency_ms: f64,
}

impl Default for DeviceSpec {
    fn default() -> Self {
        Self { rate: 48_000, ppm: 0.0, period: 480, latency_ms: 20.0 }
    }
}

impl DeviceSpec {
    fn true_rate(&self) -> f64 {
        f64::from(self.rate) * (1.0 + self.ppm * 1e-6)
    }
}

/// Speakers and a microphone in one room. The speakers play a [`Mixer`] through their own
/// resampler, like the output callback does; the microphone hears the reflections of that and
/// whatever is said near it.
pub struct Room {
    pub mixer: Mixer,
    pub speakers: DeviceSpec,
    pub mic: DeviceSpec,
    /// Loudness of the echo: 1.0 has it reach the microphone about as loud as it was played.
    pub echo: f32,
    /// Off when there's no output device or playback stopped: nothing renders.
    pub playing: bool,
    resampler: Resampler,
    /// Everything the speakers have played since they started, interleaved.
    air: Vec<f32>,
    /// Reflections: (delay in seconds, gain from the left, gain from the right).
    paths: Vec<(f64, f32, f32)>,
    /// Callbacks done, on each side.
    played: usize,
    captured: usize,
    jitter: Noise,
}

impl Room {
    pub fn new(speakers: DeviceSpec, mic: DeviceSpec) -> Self {
        let mut noise = Noise::new(99);
        // The direct sound, then ever weaker reflections over about 60 ms.
        let mut paths = vec![(0.002, 0.7, 0.5)];
        for i in 1..36 {
            let at = 0.002 + 0.0017 * f64::from(i) + 0.0008 * f64::from(noise.next());
            let gain = 0.5 * (-f64::from(i) / 9.0).exp() as f32;
            paths.push((at, gain * noise.next(), gain * noise.next()));
        }
        Self {
            mixer: Mixer::new(),
            speakers,
            mic,
            echo: 0.5,
            playing: true,
            resampler: Resampler::with_channels(48_000, speakers.rate, 2),
            air: Vec::new(),
            paths,
            played: 0,
            captured: 0,
            jitter: Noise::new(5),
        }
    }

    /// The speakers at a moment, between samples.
    fn air_at(&self, seconds: f64) -> (f32, f32) {
        let at = seconds * self.speakers.true_rate();
        if at < 0.0 {
            return (0.0, 0.0);
        }
        let (i, frac) = (at as usize, at.fract() as f32);
        let Some([l0, r0, l1, r1]) = self.air.get(i * 2..i * 2 + 4).and_then(|s| s.first_chunk()) else {
            return (0.0, 0.0);
        };
        (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
    }

    /// Runs for `seconds`. `near` is what's said at the microphone (at 48 kHz, from this room's
    /// beginning), and `on_mic(samples, echo)` gets each microphone callback's samples and how
    /// much of them was echo. Callbacks come up to 3 ms off their beat, as they do.
    pub fn run(&mut self, seconds: f64, near: &[f32], mut on_mic: impl FnMut(&[f32], &[f32])) {
        let start = (self.captured * self.mic.period) as f64 / self.mic.true_rate();
        let mut tick = vec![0.0; TICK_LEN];
        loop {
            let now = (self.captured * self.mic.period) as f64 / self.mic.true_rate();
            if now >= start + seconds {
                return;
            }
            // Speaker callbacks due by now, give or take the jitter.
            let due = now + 0.003 * f64::from(self.jitter.next());
            while (self.played * self.speakers.period) as f64 / self.speakers.true_rate() <= due {
                self.played += 1;
                let until = self.played * self.speakers.period * 2;
                while self.air.len() < until {
                    if self.playing {
                        self.mixer.render(&mut tick);
                        self.resampler.process(&tick, &mut self.air);
                    } else {
                        self.air.push(0.0);
                    }
                }
            }
            let (mut samples, mut echoes) = (Vec::new(), Vec::new());
            for i in 0..self.mic.period {
                let heard_at = now - self.mic.latency_ms / 1000.0 + i as f64 / self.mic.true_rate();
                let mut echo = 0.0;
                for &(delay, left, right) in &self.paths {
                    let (l, r) = self.air_at(heard_at - self.speakers.latency_ms / 1000.0 - delay);
                    echo += l * left + r * right;
                }
                echo *= self.echo;
                let said = (heard_at * RATE as f64).max(0.0);
                let (n, frac) = (said as usize, said.fract() as f32);
                let near = match near.get(n..n + 2) {
                    Some([a, b]) => a + (b - a) * frac,
                    _ => 0.0,
                };
                samples.push(near + echo);
                echoes.push(echo);
            }
            on_mic(&samples, &echoes);
            self.captured += 1;
        }
    }
}

/// Only what's between two frequencies, by a gentle filter each way.
pub fn band(samples: &[f32], low: f32, high: f32) -> Vec<f32> {
    let smooth = |hz: f32| 1.0 - (-TAU * hz / RATE as f32).exp();
    let (a, b) = (smooth(low), smooth(high));
    let mut state = [0.0f32; 4];
    samples
        .iter()
        .map(|&s| {
            state[0] += (s - state[0]) * b;
            state[1] += (state[0] - state[1]) * b;
            state[2] += (state[1] - state[2]) * a;
            let high = state[1] - state[2];
            state[3] += (high - state[3]) * a;
            high - state[3]
        })
        .collect()
}
